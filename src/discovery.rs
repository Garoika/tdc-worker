use super::{game_key, ChannelDropCampaign, Inventory, TwitchGqlClient};
use crate::models::StreamerChannel;
use anyhow::{ensure, Context, Result};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub(super) type GameScans = Arc<Mutex<HashMap<String, Arc<Mutex<GameCache>>>>>;

#[derive(Default)]
pub(super) struct GameCache {
    names: HashMap<String, Instant>,
    updated: Option<Instant>,
    result: Option<Arc<Scan>>,
}

#[derive(Default)]
pub struct Scan {
    channels: Vec<(StreamerChannel, Vec<ChannelDropCampaign>)>,
    frequency: HashMap<String, usize>,
    pub incomplete: bool,
}

impl Scan {
    pub fn campaigns(&self) -> impl Iterator<Item = &ChannelDropCampaign> {
        self.channels.iter().flat_map(|(_, c)| c)
    }

    pub fn on_stream(&self, channel: &StreamerChannel) -> &[ChannelDropCampaign] {
        self.channels
            .iter()
            .find(|(s, _)| s.id == channel.id && s.broadcast_id == channel.broadcast_id)
            .map_or(&[], |(_, campaigns)| campaigns.as_slice())
    }

    pub fn all_done(&self, inv: &Inventory, completed: &HashSet<String>) -> bool {
        !self.incomplete
            && !completed.is_empty()
            && (!inv.campaigns.is_empty() || !self.frequency.is_empty())
            && inv.campaigns.iter().all(|p| completed.contains(&p.campaign_id))
            && self.frequency.keys().all(|id| completed.contains(id))
    }

    pub fn choose<'a>(
        &'a self,
        inv: &Inventory,
        completed: &HashSet<String>,
        blocked: &HashMap<String, Instant>,
        priorities: &HashMap<String, usize>,
        current: Option<&str>,
    ) -> Option<(&'a StreamerChannel, &'a ChannelDropCampaign)> {
        let progress: HashMap<_, _> = inv.campaigns.iter().map(|p| (&p.campaign_id, p)).collect();
        self.channels
            .iter()
            .filter(|(s, _)| !blocked.contains_key(&s.login))
            .filter_map(|(s, camps)| {
                let mut count = 0;
                let (rank, campaign) = camps
                    .iter()
                    .filter_map(|c| {
                        if completed.contains(&c.id) {
                            return None;
                        }
                        let p = progress.get(&c.id);
                        let size = match p.and_then(|p| p.allowed_channels.as_ref()) {
                            Some(names) if !names.contains(&s.login) => return None,
                            Some(names) => names.len(),
                            None if p.is_none() && self.frequency[&c.id] < self.channels.len() => self.frequency[&c.id],
                            None => usize::MAX,
                        };
                        count += 1;
                        Some(((size, Reverse(p.map_or(0, |p| p.campaign_percentage))), c))
                    })
                    .min_by_key(|(rank, _)| *rank)?;
                let priority = priorities.get(&s.login).copied().unwrap_or(usize::MAX);
                Some((
                    (
                        rank,
                        Reverse(count),
                        rank.0 != usize::MAX && priority == usize::MAX,
                        current != Some(s.login.as_str()),
                        priority,
                    ),
                    s,
                    campaign,
                ))
            })
            .min_by_key(|(rank, _, _)| *rank)
            .map(|(_, s, c)| (s, c))
    }
}

impl TwitchGqlClient {
    pub async fn scan_game(
        &self,
        game: &str,
        priorities: &HashMap<String, usize>,
        inv: &Inventory,
    ) -> Result<Arc<Scan>> {
        let key = game_key(game);
        let entry = self.scans.lock().await.entry(key).or_default().clone();
        let mut cache = entry.lock().await;
        let now = Instant::now();
        for name in priorities.keys().chain(
            inv.campaigns
                .iter()
                .filter(|c| !c.is_completed)
                .flat_map(|c| c.allowed_channels.iter().flatten()),
        ) {
            if !name.is_empty() && name.len() <= 25 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                cache.names.insert(name.clone(), now);
            }
        }
        let ttl = if cache.result.as_ref().is_some_and(|s| !s.incomplete) {
            60
        } else {
            10
        };
        if cache.updated.is_some_and(|t| t.elapsed() < Duration::from_secs(ttl)) {
            return cache.result.clone().context("Channel lookup temporarily unavailable");
        }
        cache.names.retain(|_, t| t.elapsed() < Duration::from_secs(300));
        let names = cache.names.keys().cloned().collect::<Vec<_>>();
        let scan = self.discover(game, names).await;
        cache.updated = Some(Instant::now());
        cache.result = scan.as_ref().ok().cloned();
        scan
    }

    async fn public_query(&self, body: Value) -> Result<Value> {
        let _permit = self.scan_semaphore.acquire().await?;
        tracing::trace!(target: "tdc_http", "{}", if body.is_array() {"channel"} else {"live"});
        Ok(self
            .http
            .post(&self.public_url)
            .headers(Self::headers(""))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn discover(&self, game: &str, names: Vec<String>) -> Result<Arc<Scan>> {
        let key = game_key(game);
        let mut scan = Scan::default();
        let mut live = Vec::new();
        let mut seen = HashSet::new();
        let mut batches: Vec<_> = names.chunks(100).map(|c| c.to_vec()).collect();
        if batches.is_empty() {
            batches.push(Vec::new());
        }
        let queries = stream::iter(batches.into_iter().enumerate()).map(|(i, names)| async move {
            let query = if i == 0 {
                "query Live($names:[String!]!, $game:String!) {
                  users(logins:$names){id login stream{id game{name}}}
                  game(name:$game){streams(first:8,options:{systemFilters:[DROPS_ENABLED]}){edges{node{id broadcaster{id login} game{name}}}}}
                }"
            } else {
                "query Live($names:[String!]!) {users(logins:$names){id login stream{id game{name}}}}"
            };
            let body = json!({"query":query,"variables":{"names":names,"game":game}});
            (i, self.public_query(body).await)
        }).buffered(3);
        tokio::pin!(queries);
        while let Some((i, result)) = queries.next().await {
            let Ok(response) = result else {
                scan.incomplete = true;
                continue;
            };
            let data = &response["data"];
            scan.incomplete |= !response["errors"].is_null() || !data["users"].is_array();
            let mut add = |user: &Value, stream: &Value| {
                let (Some(id), Some(login), Some(broadcast), Some(category)) = (
                    user["id"].as_str(),
                    user["login"].as_str(),
                    stream["id"].as_str(),
                    stream["game"]["name"].as_str(),
                ) else {
                    return;
                };
                if game_key(category) == key && seen.insert(id.to_owned()) {
                    live.push(StreamerChannel {
                        id: id.into(),
                        login: login.to_ascii_lowercase(),
                        display_name: login.into(),
                        broadcast_id: Some(broadcast.into()),
                        game_name: Some(category.into()),
                    });
                }
            };
            for user in data["users"].as_array().into_iter().flatten() {
                add(user, &user["stream"]);
            }
            if i == 0 {
                let edges = &data["game"]["streams"]["edges"];
                scan.incomplete |= !edges.is_array();
                for edge in edges.as_array().into_iter().flatten() {
                    add(&edge["node"]["broadcaster"], &edge["node"]);
                }
            }
        }
        live.sort_by(|a, b| a.login.cmp(&b.login));
        let operation = |s: &StreamerChannel| {
            json!({
                "operationName": "ChannelDropsCampaigns",
                "variables":{"channelID":s.id},
                "extensions":{"persistedQuery":{"version":1,"sha256Hash": "bc073ff0bb13797898f83e93dc8009838545dec95ff7fe92243c8fa3a740f7e7"}}
            })
        };
        let requests: Vec<_> = live
            .chunks(10)
            .map(|channels| Value::Array(channels.iter().map(operation).collect()))
            .collect();
        let results = stream::iter(requests).map(|q| self.public_query(q)).buffered(3);
        tokio::pin!(results);
        for chunk in live.chunks(10) {
            let Some(Ok(Value::Array(rows))) = results.next().await else {
                scan.incomplete = true;
                continue;
            };
            if rows.len() != chunk.len() {
                scan.incomplete = true;
                continue;
            }
            for (s, row) in chunk.iter().zip(rows) {
                let Some(camps) = row["data"]["channelDropCampaigns"]
                    .as_array()
                    .filter(|_| row["errors"].is_null())
                else {
                    scan.incomplete = true;
                    continue;
                };
                let campaigns: Vec<_> = camps
                    .iter()
                    .filter_map(ChannelDropCampaign::parse)
                    .filter(|c| c.game_names.iter().any(|g| game_key(g) == key))
                    .collect();
                for c in &campaigns {
                    *scan.frequency.entry(c.id.clone()).or_default() += 1;
                }
                scan.channels.push((s.clone(), campaigns));
            }
        }
        ensure!(
            !scan.incomplete || !scan.channels.is_empty(),
            "Incomplete Twitch channel lookup"
        );
        tracing::info!(
            "{}: checked {} names, {} live channels, {} campaigns, partial={}",
            game,
            names.len(),
            scan.channels.len(),
            scan.frequency.len(),
            scan.incomplete
        );
        Ok(Arc::new(scan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(id: &str) -> Value {
        json!({"id":id,"game":{"name":"Rust"},"rewardGroups":[{
            "progressCriteria":{"requirementType":"WATCH"},"rewards":[{"id":id}]
        }]})
    }

    fn inventory(rows: &[(&str, i32, &[&str])]) -> Inventory {
        let campaigns:Vec<_> = rows.iter().map(|(id,min,names)|json!({
            "game":{"name":"Rust"},"name":"same","id":id,"status":"ACTIVE",
            "allow":{"isEnabled":!names.is_empty(),"channels":names.iter().map(|n|json!({"name":n})).collect::<Vec<_>>()},
            "timeBasedDrops":[{"requiredMinutesWatched":600,"self":{"currentMinutesWatched":min}}]
        })).collect();
        Inventory::parse(
            &json!({"data":{"currentUser":{"inventory":{"dropCampaignsInProgress":campaigns}}}}),
            "Rust",
        )
    }

    fn channels(rows: &[(&str, &[&str])]) -> Scan {
        let mut scan = Scan::default();
        for &(login, ids) in rows {
            let s = StreamerChannel {
                id: login.into(),
                login: login.into(),
                display_name: login.into(),
                game_name: Some("Rust".into()),
                broadcast_id: None,
            };
            let cs = ids
                .iter()
                .map(|id| {
                    *scan.frequency.entry(id.to_string()).or_default() += 1;
                    ChannelDropCampaign::parse(&watch(id)).unwrap()
                })
                .collect();
            scan.channels.push((s, cs));
        }
        scan
    }

    #[test]
    fn prefer_smallest_allow_list_then_progress_and_stay_on_equal_scores() {
        let scan = channels(&[("a", &["open", "wide"]), ("b", &["open", "b"]), ("c", &["open", "c"])]);
        let inv = inventory(&[
            ("open", 599, &[]),
            ("wide", 580, &["a", "d"]),
            ("b", 30, &["b"]),
            ("c", 20, &["c"]),
        ]);
        assert_eq!(inv.campaigns.len(), 4);
        assert_eq!(inv.campaigns[0].campaign_percentage, 99);
        let priorities = HashMap::from([("a".into(), 0)]);
        let chosen = scan
            .choose(&inv, &HashSet::new(), &HashMap::new(), &priorities, Some("c"))
            .unwrap();
        assert_eq!(chosen.1.id, "b");
        let inv = inventory(&[("b", 30, &["b"]), ("c", 30, &["c"]), ("wide", 580, &["a", "d"])]);
        assert_eq!(
            scan.choose(&inv, &HashSet::new(), &HashMap::new(), &priorities, Some("c"))
                .unwrap()
                .0
                .login,
            "c"
        );
    }

    #[test]
    fn progress_survives_channel_switch_and_only_counts_confirmed_viewing() {
        use crate::farm_worker::progress::{Action, Watchdog};
        let mut tracker = Watchdog::default();
        let scan = channels(&[("a", &["open"]), ("b", &["open"])]);
        let inv = inventory(&[("open", 559, &[])]);
        let done = HashSet::new();
        let a = &scan.channels[0].1;
        let b = &scan.channels[1].1;
        tracker.observe(&inv, &done, &[], "");
        tracker.start(a);
        tracker.elapsed = Duration::from_secs(299);
        assert_eq!(tracker.observe(&inv, &done, a, "a"), None);
        tracker.elapsed = Duration::from_secs(600);
        assert_eq!(tracker.observe(&inv, &done, &[], "a"), None);
        tracker.elapsed = Duration::from_secs(600);
        assert_eq!(tracker.observe(&Inventory::default(), &done, a, "a"), None);
        tracker.start(b);
        tracker.elapsed = Duration::from_secs(1);
        assert_eq!(tracker.observe(&inv, &done, b, "b").unwrap().0, Action::Diagnose);
        assert_eq!(tracker.observe(&inv, &done, b, "b"), None);
        tracker.elapsed = Duration::from_secs(300);
        assert_eq!(tracker.observe(&inv, &done, b, "b").unwrap().0, Action::Rotate);
        tracker.elapsed = Duration::from_secs(300);
        assert_eq!(tracker.observe(&inv, &HashSet::from(["open".into()]), b, "b"), None);
        let priority = HashMap::from([("a".into(), 0)]);
        assert_eq!(
            scan.choose(&inv, &done, &HashMap::new(), &priority, Some("b"))
                .unwrap()
                .0
                .login,
            "b"
        );
    }

    #[test]
    fn parallel_progress_and_mixed_threshold_protect_viewing() {
        use crate::farm_worker::progress::{Action, Watchdog};
        let mut tracker = Watchdog::default();
        let mut scan = channels(&[("a", &["open", "personal"])]);
        let live = &mut scan.channels[0].1;
        live[0].mixed_watch_minutes = 15;
        let done = HashSet::new();
        let mut inv = inventory(&[("open", 559, &[]), ("personal", 3, &["a"])]);
        tracker.observe(&inv, &done, &[], "");
        tracker.start(live);
        for minute in 1..=21 {
            tracker.elapsed = Duration::from_secs(60);
            if minute != 17 && minute != 18 {
                inv.campaigns[1].campaign_watched += 1;
            }
            assert_eq!(tracker.observe(&inv, &done, live, "a"), None);
        }
        tracker.elapsed = Duration::from_secs(60);
        assert_eq!(tracker.observe(&inv, &done, live, "a"), None);
        tracker.elapsed = Duration::from_secs(60);
        assert_eq!(tracker.observe(&inv, &done, live, "a").unwrap().0, Action::Diagnose);
    }

    #[test]
    fn offline_return_switch_and_complete() {
        let offline = channels(&[("other", &["open"])]);
        let live = channels(&[("other", &["open"]), ("rare", &["open", "exclusive"])]);
        let priority = HashMap::from([("rare".into(), 0)]);
        let mut completed = HashSet::new();
        let inv = inventory(&[("open", 200, &[]), ("exclusive", 10, &["rare"])]);
        let pick = |scan: &Scan, inv: &Inventory, done: &HashSet<String>, current| {
            scan.choose(inv, done, &HashMap::new(), &priority, current)
                .map(|(s, _)| s.login.clone())
        };
        assert_eq!(pick(&offline, &inv, &completed, None).as_deref(), Some("other"));
        assert_eq!(pick(&live, &inv, &completed, Some("other")).as_deref(), Some("rare"));
        let inv = inventory(&[("open", 600, &[]), ("exclusive", 10, &["rare"])]);
        inv.update_completed(offline.campaigns(), &mut completed);
        assert_eq!(pick(&offline, &inv, &completed, None), None);
        assert!(!offline.all_done(&inv, &completed));
        assert_eq!(pick(&live, &inv, &completed, None).as_deref(), Some("rare"));
        assert!(live
            .choose(
                &inv,
                &completed,
                &HashMap::from([("rare".into(), Instant::now())]),
                &priority,
                None
            )
            .is_none());
        let inv = inventory(&[("open", 600, &[]), ("exclusive", 600, &["rare"])]);
        inv.update_completed(live.campaigns(), &mut completed);
        assert_eq!(pick(&live, &inv, &completed, None), None);
        assert!(live.all_done(&inv, &completed));
        let mut partial = live;
        partial.incomplete = true;
        assert!(!partial.all_done(&inv, &completed));
        assert!(!Scan::default().all_done(&Inventory::default(), &completed));
    }

    #[test]
    fn restricted_campaign_never_falls_back_to_ineligible_channel() {
        let inv = inventory(&[("exclusive", 10, &["rare"])]);
        let scan = channels(&[("other", &["exclusive"])]);
        assert!(scan
            .choose(&inv, &HashSet::new(), &HashMap::new(), &HashMap::new(), None)
            .is_none());
        assert!(!scan.all_done(&inv, &HashSet::new()));
    }

    #[tokio::test]
    async fn stale_results_refresh_and_failures_are_shared_per_game() {
        let mut gql = TwitchGqlClient::new();
        gql.public_url = "invalid".into();
        let priorities = HashMap::new();
        let inv = inventory(&[("private", 1, &["someone"])]);
        assert!(gql.scan_game("Rust", &priorities, &inv).await.is_err());
        let entry = gql.scans.lock().await["rust"].clone();
        let failed_at = entry.lock().await.updated.unwrap();
        assert!(entry.lock().await.names.contains_key("someone"));
        assert!(gql.scan_game("RUST", &priorities, &inv).await.is_err());
        assert_eq!(entry.lock().await.updated, Some(failed_at));
        assert!(gql
            .scan_game("Other", &priorities, &Inventory::default())
            .await
            .is_err());
        assert_eq!(gql.scans.lock().await.len(), 2);
        let mut cache = entry.lock().await;
        cache.result = Some(Arc::new(Scan::default()));
        cache.updated = Some(Instant::now() - Duration::from_secs(61));
        drop(cache);
        assert!(gql.scan_game("Rust", &priorities, &inv).await.is_err());
        assert!(entry.lock().await.result.is_none());
    }

    #[tokio::test]
    async fn shared_scan_1043_names_300_accounts_and_ten_exclusives() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut gql = TwitchGqlClient::new();
        gql.public_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut names = HashSet::new();
            for i in 0..13 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut len = 0;
                for line in reader.by_ref().lines() {
                    let line = line.unwrap().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    assert!(!line.starts_with("authorization:"));
                    if let Some(n) = line.strip_prefix("content-length: ") {
                        len = n.parse().unwrap();
                    }
                }
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let reply = if i < 11 {
                    let batch = body["variables"]["names"].as_array().unwrap();
                    assert!(batch.len() <= 100);
                    let mut users = Vec::new();
                    for name in batch {
                        let login = name.as_str().unwrap();
                        assert!(names.insert(login.to_owned()));
                        if login[1..].parse::<usize>().unwrap() < 11 {
                            users.push(json!({"id":login,"login":login,"stream":{"id":"1","game":{"name":"Rust"}}}));
                        }
                    }
                    json!({"data":{"users":users,"game":{"streams":{"edges":[{"node":{"id":"1","game":{"name":"Rust"},"broadcaster":{"id":"s0","login":"s0"}}}]}}}})
                } else {
                    let batch = body.as_array().unwrap();
                    assert!(batch.len() <= 10);
                    Value::Array(
                        batch
                            .iter()
                            .map(|op| {
                                let id = op["variables"]["channelID"].as_str().unwrap();
                                let mut camps = vec![watch("open")];
                                if id != "s0" {
                                    camps.push(watch(id));
                                }
                                json!({"data":{"channelDropCampaigns":camps}})
                            })
                            .collect(),
                    )
                };
                let data = reply.to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    data.len(),
                    data
                )
                .unwrap();
            }
            assert_eq!(names.len(), 1043);
        });
        let priorities: HashMap<_, _> = (0..1043).map(|i| (format!("s{i}"), i)).collect();
        let inv = Inventory::default();
        let start = Instant::now();
        let results = futures_util::future::join_all((0..300).map(|_| gql.scan_game("Rust", &priorities, &inv))).await;
        let scan = results[0].as_ref().unwrap();
        assert!(!scan.incomplete);
        assert_eq!(scan.channels.len(), 11);
        assert_eq!(scan.frequency.len(), 11);
        assert!(results.iter().all(|r| Arc::ptr_eq(scan, r.as_ref().unwrap())));
        server.join().unwrap();
        println!(
            "300 callers, 1043 names, 11 live, 13 HTTP requests in {:?}",
            start.elapsed()
        );
        let mut done = HashSet::new();
        let mut current = "s0".to_owned();
        for i in 1..=10 {
            let (s, c) = scan
                .choose(&inv, &done, &HashMap::new(), &priorities, Some(&current))
                .unwrap();
            assert_eq!(s.login, format!("s{i}"));
            assert_eq!(c.id, s.login);
            current = s.login.clone();
            done.insert(c.id.clone());
        }
        assert_eq!(
            scan.choose(&inv, &done, &HashMap::new(), &priorities, Some(&current))
                .unwrap()
                .1
                .id,
            "open"
        );
        assert_eq!(
            scan.choose(&inv, &HashSet::new(), &HashMap::new(), &priorities, None)
                .unwrap()
                .0
                .login,
            "s1"
        );
        assert!(Arc::ptr_eq(
            scan,
            &gql.scan_game("RUST", &priorities, &inv).await.unwrap()
        ));
    }
}
