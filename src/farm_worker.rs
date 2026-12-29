use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::hls_watcher::HlsWatcher;
use crate::models::{
    AccountCredentials, AccountRuntimeStatus, CampaignMinutes, CampaignProgressInfo, IpcEvent, StreamerChannel,
    TelemetryPayload,
};
use crate::spade::SpadeClient;
use crate::twitch_gql::TwitchGqlClient;

async fn interruptible_sleep(cancel_token: &CancellationToken, secs: u64) -> bool {
    tokio::select! {
        _ = cancel_token.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_secs(secs)) => false,
    }
}

fn telemetry_from_campaign(
    camp_info: &CampaignProgressInfo,
    active_streamer: Option<String>,
    is_actively_watching: bool,
) -> TelemetryPayload {
    TelemetryPayload {
        campaign_name: camp_info.campaign_name.clone(),
        current_drop: camp_info.drop_name.clone(),
        drop_name: camp_info.drop_name.clone(),
        current_minutes: camp_info.drop_watched,
        required_minutes: camp_info.drop_required,
        drop_watched: camp_info.drop_watched,
        drop_required: camp_info.drop_required,
        campaign_watched: camp_info.campaign_watched,
        campaign_total: camp_info.campaign_total,
        campaign_percentage: camp_info.campaign_percentage.min(100),
        drop_index: camp_info.drop_index,
        drop_total: camp_info.drop_total,
        active_streamer,
        is_actively_watching,
        is_completed: camp_info.is_completed,
        ..Default::default()
    }
}

pub async fn run_account_worker(
    job_id: String,
    account_id: String,
    mut account: AccountCredentials,
    target_game: String,
    priority_streamers: Vec<String>,
    gql: TwitchGqlClient,
    spade: SpadeClient,
    status_tx: Option<mpsc::Sender<AccountRuntimeStatus>>,
    event_tx: Option<mpsc::Sender<IpcEvent>>,
    cancel_token: CancellationToken,
) {
    let acc_tag = if !account.login.is_empty() {
        account.login.clone()
    } else {
        account_id.clone()
    };

    let jitter_ms = job_id
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64))
        % 5000;
    if jitter_ms > 0 {
        tokio::select! {
            _ = cancel_token.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(jitter_ms)) => {}
        }
    }

    info!("[{}] Authenticating account via Twitch GQL...", acc_tag);

    let mut had_auth_error = false;
    let (user_id, login) = loop {
        if cancel_token.is_cancelled() {
            return;
        }
        match gql.validate_token(&account.auth_token).await {
            Ok(res) => {
                if had_auth_error {
                    if let Some(tx) = &event_tx {
                        let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                        let _ = tx
                            .send(IpcEvent::ContainerEvent {
                                job_id: job_id.clone(),
                                container_id: cid,
                                event: "spawned".to_string(),
                                status: "running".to_string(),
                                error: None,
                            })
                            .await;
                    }
                }
                break res;
            }
            Err(err) => {
                if cancel_token.is_cancelled() {
                    return;
                }
                had_auth_error = true;
                let err_text = format!("Token validation failed: {} (retrying in 30s)", err);
                error!("[{}] {}", acc_tag, err_text);
                if let Some(tx) = &status_tx {
                    let _ = tx
                        .send(AccountRuntimeStatus {
                            login: acc_tag.clone(),
                            state: "ERROR_RETRY".to_string(),
                            current_game: target_game.clone(),
                            current_channel: "-".to_string(),
                            drop_name: "-".to_string(),
                            progress_minutes: 0,
                            required_minutes: 0,
                            percent: 0.0,
                            spade_count: 0,
                            hls_segments_checked: 0,
                        })
                        .await;
                }
                if let Some(tx) = &event_tx {
                    let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                    let _ = tx
                        .send(IpcEvent::ContainerEvent {
                            job_id: job_id.clone(),
                            container_id: cid,
                            event: "error".to_string(),
                            status: "running".to_string(),
                            error: Some(err_text),
                        })
                        .await;
                }
                tokio::select! {
                    _ = cancel_token.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
            }
        }
    };

    account.user_id = Some(user_id.clone());
    account.login = login.clone();
    let acc_tag = login.clone();

    info!("[{}] Authenticated successfully! User ID: {}", acc_tag, user_id);

    let mut hls = HlsWatcher::new();
    let mut total_spades: u32 = 0;
    let mut total_hls_segments: u32 = 0;
    let mut current_streamer: Option<StreamerChannel> = None;
    let mut streamer_blacklist: HashMap<String, std::time::Instant> = HashMap::new();
    let mut completed_campaign_ids: HashSet<String> = HashSet::new();
    let mut completed_sent = false;
    let mut last_progress = None;
    let mut stalled_ticks = 0;
    let priorities: HashMap<_, _> = priority_streamers
        .iter()
        .enumerate()
        .rev()
        .map(|(i, s)| (s.trim().trim_start_matches('@').to_ascii_lowercase(), i))
        .collect();
    let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);

    while !cancel_token.is_cancelled() {
        streamer_blacklist.retain(|_, added| added.elapsed() < Duration::from_secs(900));
        let lookup = async {
            let inv = gql
                .fetch_inventory_campaign_progress(&account.auth_token, &target_game)
                .await?;
            let scan = gql.scan_game(&target_game, &priorities, &inv).await?;
            Ok::<_, anyhow::Error>((inv, scan))
        };
        let result = tokio::select! {
            _ = cancel_token.cancelled() => break,
            r = lookup => r,
        };
        let (inventory, scan) = match result {
            Ok(pair) => pair,
            Err(err) => {
                warn!("[{}] Cannot refresh campaigns: {}", acc_tag, err);
                if interruptible_sleep(&cancel_token, 15).await {
                    break;
                }
                continue;
            }
        };
        inventory.update_completed(scan.campaigns(), &mut completed_campaign_ids);
        let current = current_streamer.as_ref().map(|s| s.login.as_str());
        let choice = scan.choose(
            &inventory,
            &completed_campaign_ids,
            &streamer_blacklist,
            &priorities,
            current,
        );
        let done = scan.all_done(&inventory, &completed_campaign_ids);
        let mut joined = false;
        let primary = if let Some((chosen, campaign)) = choice {
            if !current_streamer
                .as_ref()
                .is_some_and(|s| s.id == chosen.id && s.broadcast_id == chosen.broadcast_id)
            {
                let connect = async {
                    let pt = gql.fetch_playback_token(&account.auth_token, &chosen.login).await?;
                    hls.resolve_media_playlist(&chosen.login, &pt.signature, &pt.value)
                        .await
                };
                let result = tokio::select! {
                    _ = cancel_token.cancelled() => break,
                    r = connect => r,
                };
                if let Err(err) = result {
                    warn!("[{}] Cannot join {}: {}", acc_tag, chosen.login, err);
                    streamer_blacklist.insert(chosen.login.clone(), std::time::Instant::now());
                    if interruptible_sleep(&cancel_token, 2).await {
                        break;
                    }
                    continue;
                }
                info!("[{}] Joined {} for {}", acc_tag, chosen.login, campaign.id);
                current_streamer = Some(chosen.clone());
                joined = true;
            }
            let p = inventory.campaigns.iter().find(|p| p.campaign_id == campaign.id);
            let progress = (
                campaign.id.clone(),
                p.map(|p| (p.campaign_watched, p.drop_index, p.drop_watched)),
            );
            if joined || last_progress.as_ref() != Some(&progress) {
                stalled_ticks = 0;
            } else {
                stalled_ticks += 1;
            }
            last_progress = Some(progress);
            // Some mixed campaigns only report a reward once the watch threshold is reached.
            if stalled_ticks > (campaign.mixed_watch_minutes * 60).div_ceil(50).max(10) {
                warn!("[{}] No progress on {}, rotating", acc_tag, chosen.login);
                streamer_blacklist.insert(chosen.login.clone(), std::time::Instant::now());
                current_streamer = None;
                continue;
            }
            p
        } else {
            current_streamer = None;
            inventory.primary().filter(|p| {
                if done {
                    p.is_completed
                } else {
                    !completed_campaign_ids.contains(&p.campaign_id)
                }
            })
        };
        let channel = current_streamer.as_ref().map(|s| s.login.clone());
        let mut payload = if let Some(p) = primary {
            telemetry_from_campaign(p, channel.clone(), channel.is_some())
        } else {
            let title = if done {
                "Completed"
            } else if channel.is_some() {
                "Starting new campaign..."
            } else {
                "Searching..."
            };
            TelemetryPayload {
                campaign_name: format!("{} Drop", target_game),
                current_drop: title.into(),
                drop_name: title.into(),
                campaign_percentage: if done { 100 } else { 0 },
                active_streamer: channel.clone(),
                is_actively_watching: channel.is_some(),
                ..Default::default()
            }
        };
        payload.is_completed = done;
        payload.campaigns = inventory
            .campaigns
            .iter()
            .map(|p| CampaignMinutes {
                id: p.campaign_id.clone(),
                watched: p.campaign_watched,
                total: p.campaign_total,
                completed: completed_campaign_ids.contains(&p.campaign_id),
            })
            .collect();
        let earned: Vec<_> = inventory
            .campaigns
            .iter()
            .flat_map(|p| p.earned_drops.iter().cloned())
            .collect();
        payload.claimed_drops = (!earned.is_empty()).then_some(earned);
        let state = if done {
            "COMPLETED"
        } else if channel.is_some() {
            "FARMING"
        } else {
            "SEARCHING"
        };
        info!(
            "[{}] {} {} | {} | {}/{} min | {} campaigns | HLS {} | Spades {}",
            acc_tag,
            state,
            channel.as_deref().unwrap_or("-"),
            payload.drop_name,
            payload.campaign_watched,
            payload.campaign_total,
            payload.campaigns.len(),
            total_hls_segments,
            total_spades
        );
        if let Some(tx) = &status_tx {
            let _ = tx
                .send(AccountRuntimeStatus {
                    login: acc_tag.clone(),
                    state: state.into(),
                    current_game: target_game.clone(),
                    current_channel: channel.unwrap_or_else(|| "-".into()),
                    drop_name: payload.drop_name.clone(),
                    progress_minutes: payload.campaign_watched,
                    required_minutes: payload.campaign_total,
                    percent: payload.campaign_percentage as f32,
                    spade_count: total_spades,
                    hls_segments_checked: total_hls_segments,
                })
                .await;
        }
        if let Some(tx) = &event_tx {
            if joined || done != completed_sent {
                let _ = tx
                    .send(IpcEvent::ContainerEvent {
                        job_id: job_id.clone(),
                        container_id: cid.clone(),
                        event: if done { "completed" } else { "spawned" }.into(),
                        status: if done { "completed" } else { "running" }.into(),
                        error: None,
                    })
                    .await;
            }
            let _ = tx
                .send(IpcEvent::TelemetryUpdate {
                    job_id: job_id.clone(),
                    account_id: account_id.clone(),
                    account_login: acc_tag.clone(),
                    game: target_game.clone(),
                    container_id: cid.clone(),
                    telemetry: payload,
                })
                .await;
        }
        completed_sent = done;
        let Some(streamer) = current_streamer.clone() else {
            if interruptible_sleep(&cancel_token, 60).await {
                break;
            }
            continue;
        };
        const POLLS_PER_TICK: u64 = 5;
        const POLL_SECONDS: u64 = 10;
        let mut hls_err_count = 0;
        for _ in 0..POLLS_PER_TICK {
            if cancel_token.is_cancelled() {
                break;
            }

            match hls.poll_and_head_segments().await {
                Ok(count) => {
                    total_hls_segments += count;
                    hls_err_count = 0;
                }
                Err(err) => {
                    debug!("[{}] HLS poll error: {}", acc_tag, err);
                    hls_err_count += 1;
                    if hls_err_count >= 3 {
                        warn!(
                            "[{}] Streamer '{}' HLS stream ended or unreachable. Rotating...",
                            acc_tag, streamer.login
                        );
                        streamer_blacklist.insert(streamer.login.to_lowercase(), std::time::Instant::now());
                        current_streamer = None;
                        break;
                    }
                }
            }

            if interruptible_sleep(&cancel_token, POLL_SECONDS).await {
                break;
            }
        }

        if current_streamer.is_none() {
            continue;
        }

        if cancel_token.is_cancelled() {
            break;
        }

        // Send Spade minute-watched heartbeat
        let bcast_id = streamer.broadcast_id.as_deref().unwrap_or("0");
        match spade
            .send_minute_watched(&account.auth_token, &user_id, &streamer.id, bcast_id)
            .await
        {
            Ok(true) => {
                total_spades += 1;
                debug!("[{}] Spade minute-watched sent (#{})", acc_tag, total_spades);
            }
            Ok(false) => {
                debug!("[{}] Spade rejected or failed", acc_tag);
            }
            Err(err) => {
                debug!("[{}] Spade network error: {}", acc_tag, err);
            }
        }
    }

    info!("[{}] Account worker stopped cleanly.", acc_tag);
}
