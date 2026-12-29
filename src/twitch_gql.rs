use std::collections::{HashMap, HashSet};
use chrono::{DateTime, FixedOffset};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{RwLock, Semaphore};
use anyhow::{Context, Result, anyhow};
use reqwest::header::{HeaderMap, HeaderValue, HeaderName};
use serde_json::{json, Value};
use crate::models::{CampaignProgressInfo, DropCurrentSession, PlaybackToken, StreamerChannel};

pub const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
pub const GQL_URL: &str = "https://gql.twitch.tv/gql";

#[derive(Clone, Debug, PartialEq)]
struct Reward {
    id: String,
    name: String,
}

impl Reward {
    fn parse(value: &Value) -> Option<Self> {
        let id = value["id"].as_str().unwrap_or_default().trim();
        let name = value["name"].as_str().unwrap_or_default().trim();
        if id.is_empty() && name.is_empty() {
            return None;
        }
        Some(Self { id: id.into(), name: name.into() })
    }
}

fn timestamp(value: &Value) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok()
}

#[derive(Clone, Debug)]
pub struct ChannelDropCampaign {
    pub id: String,
    game_names: Vec<String>,
    start_at: Option<DateTime<FixedOffset>>,
    watch_rewards: Vec<Reward>,
    pub mixed_watch_minutes: u64,
}

impl ChannelDropCampaign {
    fn parse(c: &Value) -> Option<Self> {
        let id = c["id"].as_str()?.trim();
        let groups = c["rewardGroups"].as_array()?;
        if id.is_empty() {
            return None;
        }
        let mut game_names = Vec::new();
        let mut add_game = |value: &Value| {
            let name = value.as_str().unwrap_or_default().trim().to_lowercase();
            if !name.is_empty() && !game_names.contains(&name) {
                game_names.push(name);
            }
        };
        add_game(&c["game"]["name"]);
        let mut watch_rewards = Vec::new();
        let mut has_sub = false;
        let mut minutes = None;
        for group in groups {
            let criteria = &group["progressCriteria"];
            let kind = criteria["requirementType"].as_str().unwrap_or_default();
            has_sub |= kind.eq_ignore_ascii_case("SUB");
            if !kind.eq_ignore_ascii_case("WATCH") {
                continue;
            }
            let required = criteria["requirements"]["minutesWatched"].as_u64().unwrap_or(0);
            minutes = Some(required.max(minutes.unwrap_or(0)));
            for cat in criteria["categories"].as_array().into_iter().flatten() {
                add_game(&cat["displayName"]);
            }
            for reward in group["rewards"].as_array().into_iter().flatten().filter_map(Reward::parse) {
                if !watch_rewards.contains(&reward) {
                    watch_rewards.push(reward);
                }
            }
        }
        let minutes = minutes?;
        Some(Self {
            id: id.into(),
            game_names,
            start_at: timestamp(&c["startAt"]),
            watch_rewards,
            mixed_watch_minutes: if has_sub { minutes } else { 0 },
        })
    }
}

struct EarnedGameEventDrop {
    reward: Reward,
    last_awarded_at: Option<DateTime<FixedOffset>>,
}

#[derive(Default)]
pub struct Inventory {
    pub progress: Option<CampaignProgressInfo>,
    game_event_drops: Vec<EarnedGameEventDrop>,
}

impl Inventory {
    fn parse(json: &Value, game: &str, channel: Option<&str>) -> Self {
        // Event rewards can exist even when there is no time-based campaign.
        let events = &json["data"]["currentUser"]["inventory"]["gameEventDrops"];
        let game_event_drops = events.as_array().into_iter().flatten().filter_map(|event| {
            Some(EarnedGameEventDrop {
                reward: Reward::parse(event)?,
                last_awarded_at: timestamp(&event["lastAwardedAt"]),
            })
        }).collect();
        Self {
            progress: TwitchGqlClient::parse_inventory_campaign_info(json, game, channel),
            game_event_drops,
        }
    }

    fn completed_by_events(&self, campaign: &ChannelDropCampaign) -> bool {
        !campaign.watch_rewards.is_empty() && campaign.watch_rewards.iter().all(|reward| {
            self.game_event_drops.iter().any(|event| {
                (!reward.id.is_empty() && reward.id == event.reward.id)
                    || (!reward.name.is_empty()
                        && reward.name.eq_ignore_ascii_case(&event.reward.name)
                        && matches!((campaign.start_at, event.last_awarded_at),
                            (Some(start), Some(awarded)) if awarded >= start))
            })
        })
    }

    pub fn update_pending(&self, campaigns: &mut Vec<ChannelDropCampaign>, completed: &mut HashSet<String>) {
        if let Some(info) = &self.progress {
            completed.extend(info.completed_campaign_ids.iter().cloned());
        }
        self.retain_pending(campaigns, completed);
    }

    pub fn retain_pending(&self, campaigns: &mut Vec<ChannelDropCampaign>, completed: &mut HashSet<String>) {
        campaigns.retain(|campaign| {
            if completed.contains(&campaign.id) {
                return false;
            }
            if self.completed_by_events(campaign) {
                completed.insert(campaign.id.clone());
                return false;
            }
            true
        });
    }
}

#[derive(Clone)]
pub struct TwitchGqlClient {
    http: reqwest::Client,
    drops_cache: Arc<RwLock<HashMap<String, (Instant, Vec<ChannelDropCampaign>)>>>,
    streamer_cache: Arc<RwLock<HashMap<String, (Instant, Option<StreamerChannel>)>>>,
    auth_semaphore: Arc<Semaphore>,
}

impl TwitchGqlClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .pool_max_idle_per_host(50)
            .build()
            .expect("Failed to initialize HTTP client");
        Self {
            http,
            drops_cache: Arc::new(RwLock::new(HashMap::new())),
            streamer_cache: Arc::new(RwLock::new(HashMap::new())),
            auth_semaphore: Arc::new(Semaphore::new(20)),
        }
    }

    fn headers(auth_token: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(HeaderName::from_static("client-id"), HeaderValue::from_static(TWITCH_CLIENT_ID));
        if !auth_token.is_empty() {
            let oauth = format!("OAuth {}", auth_token);
            if let Ok(val) = HeaderValue::from_str(&oauth) {
                map.insert(HeaderName::from_static("authorization"), val);
            }
        }
        map.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/139.0.0.0 Safari/537.3"),
        );
        map
    }

    pub async fn validate_token(&self, auth_token: &str) -> Result<(String, String)> {
        let _permit = self.auth_semaphore.acquire().await.map_err(|e| anyhow!("Auth semaphore closed: {}", e))?;
        let body = json!({
            "query": "query { currentUser { id login } }"
        });

        let mut last_err = anyhow!("Unknown validate_token error");
        let backoff_secs = [2u64, 4, 8, 12, 20];

        for attempt in 0..=backoff_secs.len() {
            let resp = match self.http.post(GQL_URL)
                .headers(Self::headers(auth_token))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = anyhow!("Network error during validate_token request: {}", e);
                    if attempt < backoff_secs.len() {
                        tokio::time::sleep(std::time::Duration::from_secs(backoff_secs[attempt])).await;
                        continue;
                    }
                    return Err(last_err);
                }
            };

            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(anyhow!("Twitch GQL HTTP 401 Unauthorized"));
            }
            if !status.is_success() {
                last_err = anyhow!("Twitch GQL HTTP error: {}", status);
                if attempt < backoff_secs.len() {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff_secs[attempt])).await;
                    continue;
                }
                return Err(last_err);
            }

            let json_val: Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => {
                    last_err = anyhow!("Failed to parse validate_token JSON: {}", e);
                    if attempt < backoff_secs.len() {
                        tokio::time::sleep(std::time::Duration::from_secs(backoff_secs[attempt])).await;
                        continue;
                    }
                    return Err(last_err);
                }
            };

            if json_val.get("errors").is_some() && json_val.pointer("/data/currentUser").map(|v| v.is_null()).unwrap_or(true) {
                last_err = anyhow!("Twitch GQL returned errors: {}", json_val["errors"]);
                if attempt < backoff_secs.len() {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff_secs[attempt])).await;
                    continue;
                }
                return Err(last_err);
            }

            let user = match json_val.pointer("/data/currentUser") {
                Some(v) if !v.is_null() => v,
                _ => return Err(anyhow!("Token invalid: currentUser is null")),
            };

            let id = user.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let login = user.get("login").and_then(|v| v.as_str()).unwrap_or_default().to_string();

            if id.is_empty() || login.is_empty() {
                return Err(anyhow!("Invalid token: user ID or login missing"));
            }

            return Ok((id, login));
        }

        Err(last_err)
    }

    pub async fn fetch_streamer_by_login(&self, auth_token: &str, login: &str) -> Result<Option<StreamerChannel>> {
        let clean_login = login.trim().to_lowercase().replace('@', "");

        // Check shared cache (TTL 30s)
        {
            let cache = self.streamer_cache.read().await;
            if let Some((inserted, res)) = cache.get(&clean_login) {
                if inserted.elapsed() < std::time::Duration::from_secs(30) {
                    return Ok(res.clone());
                }
            }
        }

        let body = json!({
            "query": format!(r#"query {{ user(login: "{}") {{ id login displayName stream {{ id game {{ name }} viewersCount }} }} }}"#, clean_login)
        });

        let resp = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
            .context("Error requesting streamer by login")?;

        let json_val: Value = resp.json().await.context("Invalid streamer by login response")?;
        let user = match json_val.pointer("/data/user") {
            Some(u) if !u.is_null() => u,
            _ => {
                let mut cache = self.streamer_cache.write().await;
                cache.insert(clean_login, (Instant::now(), None));
                return Ok(None);
            }
        };

        let stream = match user.get("stream") {
            Some(s) if !s.is_null() => s,
            _ => {
                let mut cache = self.streamer_cache.write().await;
                cache.insert(clean_login, (Instant::now(), None));
                return Ok(None); // Streamer is offline
            }
        };

        let id = user.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let login = user.get("login").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let display_name = user.get("displayName").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let stream_id = stream.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());
        let game_name = stream.pointer("/game/name").and_then(|v| v.as_str()).map(|s| s.to_string());

        let res = Some(StreamerChannel {
            id,
            login,
            display_name,
            broadcast_id: stream_id,
            game_name,
        });

        let mut cache = self.streamer_cache.write().await;
        cache.insert(clean_login, (Instant::now(), res.clone()));

        Ok(res)
    }

    pub async fn fetch_playback_token(&self, auth_token: &str, channel_login: &str) -> Result<PlaybackToken> {
        let body = json!({
            "operationName": "PlaybackAccessToken",
            "variables": {
                "isLive": true,
                "login": channel_login,
                "isVod": false,
                "vodID": "",
                "platform": "web",
                "playerType": "site"
            },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "ed230aa1e33e07eebb8928504583da78a5173989fadfb1ac94be06a04f3cdbe9"
                }
            }
        });

        let resp = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
            .context("Error requesting PlaybackAccessToken")?;

        let json_val: Value = resp.json().await.context("Invalid PlaybackAccessToken response")?;
        let token_obj = json_val.pointer("/data/streamPlaybackAccessToken")
            .ok_or_else(|| anyhow!("streamPlaybackAccessToken missing"))?;

        let value = token_obj.get("value").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let signature = token_obj.get("signature").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        if value.is_empty() || signature.is_empty() {
            return Err(anyhow!("Playback token or signature is empty"));
        }

        // Check if stream playback is forbidden (e.g. mature/age-restricted, geoblocked, etc.)
        if let Ok(parsed_val) = serde_json::from_str::<Value>(&value) {
            let is_forbidden = parsed_val.pointer("/authorization/forbidden").and_then(|v| v.as_bool()).unwrap_or(false);
            if is_forbidden {
                let reason = parsed_val.pointer("/authorization/reason").and_then(|v| v.as_str()).unwrap_or("restricted");
                return Err(anyhow!("Stream playback forbidden by Twitch (reason: '{}')", reason));
            }
        }

        Ok(PlaybackToken { value, signature })
    }

    pub async fn fetch_current_session(&self, auth_token: &str, channel_login: &str) -> Result<Option<DropCurrentSession>> {
        let body = json!({
            "operationName": "DropCurrentSessionContext",
            "variables": {
                "channelLogin": channel_login
            },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "4d06b702d25d652afb9ef835d2a550031f1cf762b193523a92166f40ea3d142b"
                }
            }
        });

        let resp = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
            .context("Error requesting DropCurrentSessionContext")?;

        let json_val: Value = resp.json().await.context("Invalid DropCurrentSessionContext response")?;
        let session_val = match json_val.pointer("/data/currentUser/dropCurrentSession") {
            Some(v) if !v.is_null() => v,
            _ => return Ok(None),
        };

        let current_minutes = session_val.get("currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let required_minutes = session_val.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let drop_id = session_val.get("dropID").and_then(|v| v.as_str()).map(|s| s.to_string());
        let channel_login = session_val.pointer("/channel/name").and_then(|v| v.as_str()).map(|s| s.to_string());
        let game_name = session_val.pointer("/game/displayName").and_then(|v| v.as_str()).map(|s| s.to_string());

        Ok(Some(DropCurrentSession {
            drop_id,
            current_minutes_watched: current_minutes,
            required_minutes_watched: required_minutes,
            channel_login,
            game_name,
        }))
    }

    fn is_generic_drop_name(s: &str) -> bool {
        let s_clean = s.trim().to_lowercase();
        if s_clean.is_empty()
            || s_clean == "drop"
            || s_clean == "reward"
            || s_clean == "item"
            || s_clean == "reward item"
            || s_clean == "test"
        {
            return true;
        }
        let parts: Vec<&str> = s_clean.split_whitespace().collect();
        if parts.len() == 2 {
            let prefix = parts[0];
            let suffix = parts[1].trim_start_matches('#');
            if (prefix == "drop" || prefix == "reward" || prefix == "item" || prefix == "tier")
                && suffix.chars().all(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
        s_clean.chars().all(|c| c.is_ascii_digit())
    }

    fn extract_drop_item_name(d: &Value) -> String {
        let mut benefits = Vec::new();
        if let Some(edges) = d.get("benefitEdges").and_then(|v| v.as_array()) {
            for edge in edges {
                if let Some(name) = edge.pointer("/benefit/name").and_then(|v| v.as_str()) {
                    let clean = name.trim();
                    if !clean.is_empty() && !benefits.contains(&clean.to_string()) {
                        benefits.push(clean.to_string());
                    }
                }
            }
        }

        if !benefits.is_empty() {
            return benefits.join(" + ");
        }

        let raw_name = d.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !raw_name.is_empty() && !Self::is_generic_drop_name(raw_name) {
            return raw_name.to_string();
        }

        if !raw_name.is_empty() {
            return raw_name.to_string();
        }

        "Reward Item".to_string()
    }

    pub async fn fetch_inventory_campaign_progress(
        &self,
        auth_token: &str,
        target_game: &str,
        active_channel: Option<&str>,
    ) -> Result<Inventory> {
        let body = json!({
            "query": r#"query InventoryQuery {
              currentUser {
                inventory {
                  gameEventDrops { id name lastAwardedAt }
                  dropCampaignsInProgress {
                    id
                    name
                    status
                    allow {
                      isEnabled
                      channels {
                        name
                      }
                    }
                    game {
                      id
                      name
                    }
                    timeBasedDrops {
                      id
                      name
                      requiredMinutesWatched
                      benefitEdges {
                        benefit {
                          id
                          name
                        }
                      }
                      self {
                        isClaimed
                        currentMinutesWatched
                      }
                    }
                  }
                }
              }
            }"#
        });

        let resp = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
            .context("Error requesting InventoryQuery")?;

        let json_val: Value = resp.json().await.context("Invalid InventoryQuery response")?;
        Ok(Inventory::parse(&json_val, target_game, active_channel))
    }

    fn collect_earned_drops(drops: &[&Value], campaign_name: &str) -> Vec<crate::models::ClaimedDropItem> {
        let mut earned_drops = Vec::new();
        for d in drops {
            let req = d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let cur = d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let is_claimed = d.pointer("/self/isClaimed").and_then(|v| v.as_bool()).unwrap_or(false);
            if is_claimed || (req > 0 && cur >= req) {
                let name = Self::extract_drop_item_name(d);
                let drop_id = d.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());
                earned_drops.push(crate::models::ClaimedDropItem {
                    drop_name: name,
                    drop_id,
                    campaign_name: Some(campaign_name.to_string()),
                });
            }
        }
        earned_drops
    }

    pub fn parse_inventory_campaign_info(json_val: &Value, target_game: &str, active_channel: Option<&str>) -> Option<CampaignProgressInfo> {
        let campaigns = match json_val.pointer("/data/currentUser/inventory/dropCampaignsInProgress") {
            Some(Value::Array(arr)) => arr,
            _ => return None,
        };

        let target_clean = target_game.trim().to_lowercase();
        let mut best_campaign = None;
        let mut best_score = 0;
        let mut completed_campaign_ids = Vec::new();

        for c in campaigns {
            let g_name = c.pointer("/game/name").and_then(|v| v.as_str()).unwrap_or_default().to_lowercase();
            let c_name = c.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_lowercase();

            let matches = (!g_name.is_empty() && (g_name.contains(&target_clean) || target_clean.contains(&g_name)))
                || (!c_name.is_empty() && (c_name.contains(&target_clean) || target_clean.contains(&c_name)));

            if matches {
                let status = c.get("status").and_then(|v| v.as_str()).unwrap_or_default();
                let is_active = status.eq_ignore_ascii_case("ACTIVE");
                let is_expired = status.eq_ignore_ascii_case("EXPIRED");

                let drops_arr = c.get("timeBasedDrops").and_then(|v| v.as_array());
                let has_uncompleted_drop = drops_arr
                    .map(|drops| {
                        drops.iter().any(|d| {
                            let req = d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0);
                            let cur = d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0);
                            let is_claimed = d.pointer("/self/isClaimed").and_then(|v| v.as_bool()).unwrap_or(false);
                            !is_claimed && cur < req
                        })
                    })
                    .unwrap_or(false);

                if !has_uncompleted_drop && drops_arr.map(|d| !d.is_empty()).unwrap_or(false) {
                    if let Some(cid) = c.get("id").and_then(|v| v.as_str()) {
                        let cid_s = cid.trim().to_string();
                        if !cid_s.is_empty() && !completed_campaign_ids.contains(&cid_s) {
                            completed_campaign_ids.push(cid_s);
                        }
                    }
                }

                let base_score = if is_active && has_uncompleted_drop {
                    4
                } else if is_active {
                    3
                } else if !is_expired {
                    2
                } else {
                    1
                };
                let allow_enabled = c.pointer("/allow/isEnabled").and_then(|v| v.as_bool()).unwrap_or(false);
                let allow_channels = c.pointer("/allow/channels").and_then(|v| v.as_array());
                let channel_bonus = match (active_channel, allow_channels) {
                    (Some(ch), Some(chans)) if allow_enabled && !chans.is_empty() => {
                        if chans.iter().any(|x| x.get("name").and_then(|v| v.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(ch))) {
                            10
                        } else {
                            0
                        }
                    }
                    _ => 5,
                };
                let score = base_score + channel_bonus;

                if score > best_score {
                    best_score = score;
                    best_campaign = Some(c);
                }
            }
        }

        let c = match best_campaign {
            Some(camp) => camp,
            None => return None,
        };

        let campaign_id = c.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let campaign_name = c.get("name").and_then(|v| v.as_str()).unwrap_or("Drops Campaign").to_string();
        let drops = match c.get("timeBasedDrops").and_then(|v| v.as_array()) {
            Some(d) if !d.is_empty() => d,
            _ => return None,
        };

        // Sort a view by requiredMinutesWatched so unordered GQL arrays (e.g. Overwatch tiers) track monotonically
        let mut sorted_drops: Vec<&Value> = drops.iter().collect();
        sorted_drops.sort_by_key(|d| d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0));

        let min_req = sorted_drops.first().and_then(|d| d.get("requiredMinutesWatched")).and_then(|v| v.as_i64()).unwrap_or(0);
        let max_req = sorted_drops.last().and_then(|d| d.get("requiredMinutesWatched")).and_then(|v| v.as_i64()).unwrap_or(0);
        let is_cumulative = sorted_drops.len() > 1 && max_req > min_req;

        let all_done = sorted_drops.iter().all(|d| {
            let req = d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let cur = d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let is_claimed = d.pointer("/self/isClaimed").and_then(|v| v.as_bool()).unwrap_or(false);
            is_claimed || cur >= req
        });

        let earned_drops = Self::collect_earned_drops(&sorted_drops, &campaign_name);

        if is_cumulative {
            let campaign_total = (max_req as i32).max(1);

            let max_watched = sorted_drops
                .iter()
                .filter_map(|d| d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()))
                .max()
                .unwrap_or(0) as i32;
            let campaign_watched = max_watched.min(campaign_total);
            let campaign_percentage = ((campaign_watched as f64 / campaign_total as f64) * 100.0).round() as i32;

            let mut active_drop_name = Self::extract_drop_item_name(sorted_drops[0]);
            let mut drop_index = 1;
            let mut drop_required = (min_req as i32).max(1);
            let mut drop_watched = campaign_watched.min(drop_required);

            for (i, d) in sorted_drops.iter().enumerate() {
                let req = d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let cur = d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let is_claimed = d.pointer("/self/isClaimed").and_then(|v| v.as_bool()).unwrap_or(false);

                let prev_req = sorted_drops[..i]
                    .iter()
                    .filter_map(|pd| pd.get("requiredMinutesWatched").and_then(|v| v.as_i64()))
                    .map(|v| v as i32)
                    .filter(|&r| r < req)
                    .max()
                    .unwrap_or(0);
                let cur_segment_req = (req - prev_req).max(1);

                if !is_claimed && cur < req {
                    active_drop_name = Self::extract_drop_item_name(d);
                    drop_index = (i + 1) as i32;
                    drop_required = cur_segment_req;
                    let raw_w = if cur >= prev_req { cur - prev_req } else { cur };
                    drop_watched = raw_w.max(0).min(drop_required);
                    break;
                } else if i == sorted_drops.len() - 1 {
                    active_drop_name = Self::extract_drop_item_name(d);
                    drop_index = sorted_drops.len() as i32;
                    drop_required = cur_segment_req;
                    drop_watched = cur_segment_req;
                }
            }

            Some(CampaignProgressInfo {
                campaign_id,
                campaign_name,
                campaign_watched,
                campaign_total,
                campaign_percentage: campaign_percentage.min(100),
                drop_name: active_drop_name,
                drop_watched,
                drop_required,
                drop_index,
                drop_total: sorted_drops.len() as i32,
                is_completed: all_done,
                earned_drops,
                completed_campaign_ids,
            })
        } else {
            let mut campaign_total = 0;
            let mut campaign_watched = 0;
            let mut active_idx = 1;
            let mut active_name = Self::extract_drop_item_name(sorted_drops[0]);
            let mut active_req = sorted_drops[0].get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(60) as i32;
            let mut active_watched = sorted_drops[0].pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let mut found_active = false;

            for (i, d) in sorted_drops.iter().enumerate() {
                let req = d.get("requiredMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let cur = d.pointer("/self/currentMinutesWatched").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let is_claimed = d.pointer("/self/isClaimed").and_then(|v| v.as_bool()).unwrap_or(false);

                campaign_total += req;
                campaign_watched += cur.min(req);

                if !found_active && !is_claimed && cur < req {
                    found_active = true;
                    active_idx = (i + 1) as i32;
                    active_name = Self::extract_drop_item_name(d);
                    active_req = req;
                    active_watched = cur;
                }
            }

            campaign_total = campaign_total.max(1);
            let campaign_percentage = ((campaign_watched as f64 / campaign_total as f64) * 100.0).round() as i32;

            Some(CampaignProgressInfo {
                campaign_id,
                campaign_name,
                campaign_watched,
                campaign_total,
                campaign_percentage: campaign_percentage.min(100),
                drop_name: active_name,
                drop_watched: active_watched,
                drop_required: active_req,
                drop_index: active_idx,
                drop_total: sorted_drops.len() as i32,
                is_completed: all_done,
                earned_drops,
                completed_campaign_ids,
            })
        }
    }

    pub async fn fetch_channel_drop_campaigns(&self, auth_token: &str, channel_id: &str, target_game: &str) -> Vec<ChannelDropCampaign> {
        let target_lower = target_game.trim().to_lowercase();
        let match_games = |game_names: &[String]| -> bool {
            game_names.iter().any(|gn| !gn.is_empty() && (gn.contains(&target_lower) || target_lower.contains(gn)))
        };

        // Fast path: check shared cache (valid for 60s so new campaigns appear promptly without hammering GQL)
        {
            let cache = self.drops_cache.read().await;
            if let Some((inserted, cached_campaigns)) = cache.get(channel_id) {
                if inserted.elapsed() < std::time::Duration::from_secs(60) {
                    return cached_campaigns
                        .iter()
                        .filter(|c| match_games(&c.game_names))
                        .cloned()
                        .collect();
                }
            }
        }

        let body = json!({
            "operationName": "ChannelDropsCampaigns",
            "variables": {
                "channelID": channel_id
            },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "bc073ff0bb13797898f83e93dc8009838545dec95ff7fe92243c8fa3a740f7e7"
                }
            }
        });

        let mut channel_campaigns: Vec<ChannelDropCampaign> = Vec::new();
        let mut parsed_ok = false;

        if let Ok(resp) = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
        {
            if let Ok(json_val) = resp.json::<Value>().await {
                if let Some(campaigns) = json_val.pointer("/data/channelDropCampaigns").and_then(|v| v.as_array()) {
                    parsed_ok = true;
                    channel_campaigns.extend(campaigns.iter().filter_map(ChannelDropCampaign::parse));
                }
            }
        }

        if parsed_ok {
            let mut cache = self.drops_cache.write().await;
            cache.insert(channel_id.to_string(), (Instant::now(), channel_campaigns.clone()));
        }

        channel_campaigns
            .into_iter()
            .filter(|c| match_games(&c.game_names))
            .collect()
    }

    pub async fn fetch_streamers_for_game(&self, auth_token: &str, game_slug: &str) -> Result<Vec<StreamerChannel>> {
        let clean_slug = game_slug.trim().to_lowercase().replace(' ', "-").replace(':', "");
        let body = json!({
            "operationName": "DirectoryPage_Game",
            "variables": {
                "imageWidth": 50,
                "includeCostreaming": false,
                "slug": clean_slug,
                "options": {
                    "broadcasterLanguages": [],
                    "includeRestricted": ["SUB_ONLY_LIVE"],
                    "sort": "RELEVANCE",
                    "recommendationsContext": { "platform": "web" },
                    "requestID": "JIRA-VXP-2397",
                    "freeformTags": null,
                    "tags": [],
                    "systemFilters": ["DROPS_ENABLED"]
                },
                "sortTypeIsRecency": false,
                "limit": 10
            },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "76cb069d835b8a02914c08dc42c421d0dafda8af5b113a3f19141824b901402f"
                }
            }
        });

        let resp = self.http.post(GQL_URL)
            .headers(Self::headers(auth_token))
            .json(&body)
            .send()
            .await
            .context("Error requesting DirectoryPage_Game")?;

        let json_val: Value = resp.json().await.context("Invalid DirectoryPage_Game response")?;
        let mut streamers = Vec::new();

        if let Some(edges) = json_val.pointer("/data/game/streams/edges").and_then(|v| v.as_array()) {
            for edge in edges {
                if let Some(node) = edge.get("node") {
                    let broadcaster = node.get("broadcaster");
                    let id = broadcaster.and_then(|b| b.get("id")).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let login = broadcaster.and_then(|b| b.get("login")).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let display_name = broadcaster.and_then(|b| b.get("displayName")).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let stream_id = node.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());

                    if !login.is_empty() {
                        streamers.push(StreamerChannel {
                            id,
                            login,
                            display_name,
                            broadcast_id: stream_id,
                            game_name: Some(game_slug.to_string()),
                        });
                    }
                }
            }
        }

        Ok(streamers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_campaign(name: &str, status: &str, drops: Vec<(i64, i64, bool)>) -> Value {
        let time_based_drops: Vec<Value> = drops.into_iter().enumerate().map(|(i, (req, cur, claimed))| {
            json!({
                "id": format!("drop_{}", i),
                "name": format!("Item {}", i + 1),
                "requiredMinutesWatched": req,
                "benefitEdges": [{
                    "benefit": {
                        "id": format!("b_{}", i),
                        "name": format!("Item {}", i + 1)
                    }
                }],
                "self": {
                    "currentMinutesWatched": cur,
                    "isClaimed": claimed
                }
            })
        }).collect();

        json!({
            "id": format!("camp_{}", name),
            "name": name,
            "status": status,
            "game": {
                "id": "12345",
                "name": "Escape from Tarkov"
            },
            "timeBasedDrops": time_based_drops
        })
    }

    fn mixed_campaign() -> Value {
        json!({
            "id": "mixed",
            "startAt": "2026-12-27T15:00:00Z",
            "rewardGroups": [
                {"progressCriteria": {"requirementType": "SUB"}, "rewards": [{"id": "sub"}]},
                {"progressCriteria": {
                    "requirementType": "WATCH",
                    "requirements": {"minutesWatched": 15},
                    "categories": [{"displayName": "Escape from Tarkov"}]
                }, "rewards": [{"id": "r1", "name": "Quest Drops"}]}
            ]
        })
    }

    fn inventory(events: Value) -> Inventory {
        Inventory::parse(&json!({"data": {"currentUser": {"inventory": {
            "gameEventDrops": events
        }}}}), "Escape from Tarkov", None)
    }

    #[test]
    fn event_only_progress_is_account_local() {
        let campaign = ChannelDropCampaign::parse(&mixed_campaign()).unwrap();
        assert_eq!(campaign.game_names, ["escape from tarkov"]);
        assert_eq!(campaign.mixed_watch_minutes, 15);
        assert_eq!(campaign.watch_rewards.len(), 1);
        let mut pending = vec![campaign.clone()];
        let mut completed = HashSet::new();
        inventory(json!([{"id": "sub"}])).update_pending(&mut pending, &mut completed);
        assert_eq!(pending.len(), 1);
        let earned = inventory(json!([{"id": "r1", "game": null}]));
        assert!(earned.progress.is_none());
        earned.update_pending(&mut pending, &mut completed);
        assert!(pending.is_empty());
        assert!(completed.contains("mixed"));
        assert!(!inventory(Value::Null).completed_by_events(&campaign));
        assert!(!Inventory::parse(&json!({}), "Rust", None).completed_by_events(&campaign));
    }

    #[test]
    fn reward_name_requires_valid_campaign_window() {
        let mut campaign = ChannelDropCampaign::parse(&mixed_campaign()).unwrap();
        let matches = |campaign: &ChannelDropCampaign, at: &str| {
            inventory(json!([{"id": "other", "name": " quest DROPS ", "lastAwardedAt": at}]))
                .completed_by_events(campaign)
        };
        assert!(matches(&campaign, "2026-12-27T15:15:55.205Z"));
        assert!(matches(&campaign, "2026-12-27T18:00:00+03:00"));
        assert!(!matches(&campaign, "2026-12-27T17:59:59+03:00"));
        assert!(!matches(&campaign, "invalid"));
        campaign.start_at = None;
        assert!(!matches(&campaign, "2026-12-27T15:15:55Z"));
        assert!(inventory(json!([{"id": "r1"}])).completed_by_events(&campaign));
    }

    #[test]
    fn all_watch_rewards_required_alongside_regular_progress() {
        let mut channel = mixed_campaign();
        channel["rewardGroups"][1]["rewards"] = json!([{"id":"r1"}, {"id":"r2"}, {"id":"r2"}, {}]);
        let mut campaign = ChannelDropCampaign::parse(&channel).unwrap();
        assert_eq!(campaign.watch_rewards.len(), 2);
        assert!(!inventory(json!([{"id":"r1"}])).completed_by_events(&campaign));
        let payload = json!({"data":{"currentUser":{"inventory":{
            "gameEventDrops": [{"id":"r1"}, {"id":"r2"}],
            "dropCampaignsInProgress": [make_campaign("Day 2", "ACTIVE", vec![(60, 60, false)])]
        }}}});
        let inv = Inventory::parse(&payload, "Escape from Tarkov", None);
        let mut completed = HashSet::new();
        inv.update_pending(&mut vec![campaign.clone()], &mut completed);
        assert!(completed.contains("camp_Day 2"));
        assert!(completed.contains("mixed"));
        campaign.watch_rewards.clear();
        assert!(!inv.completed_by_events(&campaign));
        channel["rewardGroups"][1]["progressCriteria"]["requirementType"] = json!("SUB");
        assert!(ChannelDropCampaign::parse(&channel).is_none());
    }

    #[test]
    fn test_three_campaigns_progression() {
        // Campaign 1: Finished (60/60 min, completed)
        let camp1_done = make_campaign("Campaign 1", "ACTIVE", vec![(60, 60, false)]);
        // Campaign 2: In progress (30/60 min)
        let camp2_prog = make_campaign("Campaign 2", "ACTIVE", vec![(60, 30, false)]);
        // Campaign 3: Not started (0/60 min)
        let camp3_wait = make_campaign("Campaign 3", "ACTIVE", vec![(60, 0, false)]);

        let payload_stage1 = json!({
            "data": {
                "currentUser": {
                    "inventory": {
                        "dropCampaignsInProgress": [
                            camp1_done.clone(),
                            camp2_prog.clone(),
                            camp3_wait.clone()
                        ]
                    }
                }
            }
        });

        // Stage 1: Campaign 1 is finished, Campaign 2 is active
        let res1 = TwitchGqlClient::parse_inventory_campaign_info(&payload_stage1, "Escape from Tarkov", None).unwrap();
        assert_eq!(res1.campaign_name, "Campaign 2");
        assert_eq!(res1.campaign_watched, 30);
        assert_eq!(res1.campaign_total, 60);
        assert_eq!(res1.is_completed, false);

        // Stage 2: Campaign 1 is finished, Campaign 2 is now ALSO finished (60/60), Campaign 3 is in progress
        let camp2_done = make_campaign("Campaign 2", "ACTIVE", vec![(60, 60, false)]);
        let payload_stage2 = json!({
            "data": {
                "currentUser": {
                    "inventory": {
                        "dropCampaignsInProgress": [
                            camp1_done.clone(),
                            camp2_done.clone(),
                            camp3_wait.clone()
                        ]
                    }
                }
            }
        });

        let res2 = TwitchGqlClient::parse_inventory_campaign_info(&payload_stage2, "Escape from Tarkov", None).unwrap();
        assert_eq!(res2.campaign_name, "Campaign 3");
        assert_eq!(res2.campaign_watched, 0);
        assert_eq!(res2.campaign_total, 60);
        assert_eq!(res2.is_completed, false);

        // Stage 3: ALL 3 campaigns are finished (60/60)
        let camp3_done = make_campaign("Campaign 3", "ACTIVE", vec![(60, 60, false)]);
        let payload_stage3 = json!({
            "data": {
                "currentUser": {
                    "inventory": {
                        "dropCampaignsInProgress": [
                            camp1_done,
                            camp2_done,
                            camp3_done
                        ]
                    }
                }
            }
        });

        let res3 = TwitchGqlClient::parse_inventory_campaign_info(&payload_stage3, "Escape from Tarkov", None).unwrap();
        assert_eq!(res3.is_completed, true);
        assert_eq!(res3.completed_campaign_ids, vec!["camp_Campaign 1", "camp_Campaign 2", "camp_Campaign 3"]);
    }

    #[test]
    fn test_unsorted_multi_tier_campaign_overwatch() {
        // Exact unordered shape returned by Twitch GQL for World Finals Days 1 & 2
        let camp_in_progress = json!({
            "id": "06f04566-15ae-4c10-9377-559bc2c058fd",
            "name": "World Finals Days 1 & 2",
            "status": "ACTIVE",
            "game": { "id": "515025", "name": "Overwatch" },
            "timeBasedDrops": [
                { "id": "d0", "name": "Har Gow Weapon Charm", "requiredMinutesWatched": 420, "benefitEdges": [], "self": { "currentMinutesWatched": 420, "isClaimed": false } },
                { "id": "d1", "name": "Esports Loot Box", "requiredMinutesWatched": 480, "benefitEdges": [], "self": { "currentMinutesWatched": 442, "isClaimed": false } },
                { "id": "d2", "name": "200 Cheer", "requiredMinutesWatched": 30, "benefitEdges": [], "self": { "currentMinutesWatched": 30, "isClaimed": false } },
                { "id": "d3", "name": "100 Comp", "requiredMinutesWatched": 60, "benefitEdges": [], "self": { "currentMinutesWatched": 60, "isClaimed": false } },
                { "id": "d4", "name": "Spray", "requiredMinutesWatched": 120, "benefitEdges": [], "self": { "currentMinutesWatched": 120, "isClaimed": false } },
                { "id": "d5", "name": "Card", "requiredMinutesWatched": 180, "benefitEdges": [], "self": { "currentMinutesWatched": 180, "isClaimed": false } },
                { "id": "d6", "name": "Box 2", "requiredMinutesWatched": 300, "benefitEdges": [], "self": { "currentMinutesWatched": 300, "isClaimed": false } },
                { "id": "d7", "name": "Spray 2", "requiredMinutesWatched": 330, "benefitEdges": [], "self": { "currentMinutesWatched": 330, "isClaimed": false } },
                { "id": "d8", "name": "Points 2", "requiredMinutesWatched": 360, "benefitEdges": [], "self": { "currentMinutesWatched": 360, "isClaimed": false } },
                { "id": "d9", "name": "Card 2", "requiredMinutesWatched": 390, "benefitEdges": [], "self": { "currentMinutesWatched": 390, "isClaimed": false } }
            ]
        });
        let payload = json!({
            "data": { "currentUser": { "inventory": { "dropCampaignsInProgress": [camp_in_progress] } } }
        });

        let res = TwitchGqlClient::parse_inventory_campaign_info(&payload, "Overwatch 2", None).unwrap();
        assert_eq!(res.campaign_id, "06f04566-15ae-4c10-9377-559bc2c058fd");
        assert_eq!(res.campaign_total, 480);
        assert_eq!(res.campaign_watched, 442);
        assert_eq!(res.drop_index, 10);
        assert_eq!(res.drop_total, 10);
        assert_eq!(res.drop_name, "Esports Loot Box");
        assert_eq!(res.drop_watched, 22);
        assert_eq!(res.drop_required, 60);
        assert!(!res.is_completed);
        assert!(res.completed_campaign_ids.is_empty());

        // When final drop hits 480/480, campaign becomes completed
        let mut payload_done = payload;
        payload_done["data"]["currentUser"]["inventory"]["dropCampaignsInProgress"][0]["timeBasedDrops"][1]["self"]["currentMinutesWatched"] = json!(480);
        let res_done = TwitchGqlClient::parse_inventory_campaign_info(&payload_done, "Overwatch 2", None).unwrap();
        assert!(res_done.is_completed);
        assert_eq!(res_done.campaign_watched, 480);
        assert_eq!(res_done.completed_campaign_ids, vec!["06f04566-15ae-4c10-9377-559bc2c058fd"]);
    }
}
