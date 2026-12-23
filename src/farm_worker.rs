use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn, error, debug};

use crate::models::{AccountCredentials, AccountRuntimeStatus, CampaignProgressInfo, StreamerChannel, IpcEvent, TelemetryPayload};
use crate::twitch_gql::TwitchGqlClient;
use crate::hls_watcher::HlsWatcher;
use crate::spade::SpadeClient;

async fn interruptible_sleep(cancel_token: &CancellationToken, secs: u64) -> bool {
    tokio::select! {
        _ = cancel_token.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_secs(secs)) => false,
    }
}

fn is_matching_game(current_game: Option<&str>, target_game: &str) -> bool {
    let cur = current_game.unwrap_or("").trim().to_lowercase();
    let tgt = target_game.trim().to_lowercase();
    !cur.is_empty() && !tgt.is_empty() && (cur.contains(&tgt) || tgt.contains(&cur))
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
        claimed_drops: if camp_info.earned_drops.is_empty() {
            None
        } else {
            Some(camp_info.earned_drops.clone())
        },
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
        format!("token_{}...", &account.auth_token[..account.auth_token.len().min(8)])
    };

    let jitter_ms = job_id.bytes().fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64)) % 5000;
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
                        let _ = tx.send(IpcEvent::ContainerEvent {
                            job_id: job_id.clone(),
                            container_id: cid,
                            event: "spawned".to_string(),
                            status: "running".to_string(),
                            error: None,
                        }).await;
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
                    let _ = tx.send(AccountRuntimeStatus {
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
                    }).await;
                }
                if let Some(tx) = &event_tx {
                    let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                    let _ = tx.send(IpcEvent::ContainerEvent {
                        job_id: job_id.clone(),
                        container_id: cid,
                        event: "error".to_string(),
                        status: "running".to_string(),
                        error: Some(err_text),
                    }).await;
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
    let mut active_channel_campaign_ids: HashSet<String> = HashSet::new();
    let mut new_camp_wait_ticks: u8 = 0;
    let mut completed_sent = false;
    let mut last_telemetry: Option<TelemetryPayload> = None;

    let emit_idle_telemetry = |event_tx: &Option<mpsc::Sender<IpcEvent>>,
                               last_telemetry: &Option<TelemetryPayload>,
                               job_id: &str,
                               account_id: &str,
                               acc_tag: &str,
                               target_game: &str,
                               completed: bool| {
        let event_tx = event_tx.clone();
        let mut payload = last_telemetry.clone().unwrap_or_else(|| TelemetryPayload {
            campaign_name: format!("{} Drop", target_game),
            current_drop: if completed { "Completed".to_string() } else { "Searching...".to_string() },
            drop_name: if completed { "Completed".to_string() } else { "Searching...".to_string() },
            current_minutes: 0,
            required_minutes: 0,
            drop_watched: 0,
            drop_required: 0,
            campaign_watched: 0,
            campaign_total: 0,
            campaign_percentage: if completed { 100 } else { 0 },
            drop_index: 0,
            drop_total: 0,
            active_streamer: None,
            is_actively_watching: false,
            is_completed: completed,
            claimed_drops: None,
        });
        payload.active_streamer = None;
        payload.is_actively_watching = false;
        payload.is_completed = completed;
        if completed && payload.campaign_total > 0 {
            payload.campaign_percentage = 100;
        }
        let job_id = job_id.to_string();
        let account_id = account_id.to_string();
        let acc_tag = acc_tag.to_string();
        let target_game = target_game.to_string();
        async move {
            if let Some(tx) = &event_tx {
                let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                let _ = tx.send(IpcEvent::TelemetryUpdate {
                    job_id,
                    account_id,
                    account_login: acc_tag,
                    game: target_game,
                    container_id: cid,
                    telemetry: payload,
                }).await;
            }
        }
    };

    while !cancel_token.is_cancelled() {
        // Expire blacklisted streamers older than 15 minutes
        streamer_blacklist.retain(|_, added| added.elapsed() < Duration::from_secs(900));

        // Find a live streamer with an uncompleted campaign for target game if not watching
        if current_streamer.is_none() {
            let mut inv_has_uncompleted = false;
            let mut inv_all_done = false;

            if let Ok(Some(camp_info)) = gql.fetch_inventory_campaign_progress(&account.auth_token, &target_game, None).await {
                for cid in &camp_info.completed_campaign_ids {
                    completed_campaign_ids.insert(cid.clone());
                }
                inv_has_uncompleted = !camp_info.is_completed;
                inv_all_done = camp_info.is_completed;
                if camp_info.is_completed || last_telemetry.is_none() {
                    last_telemetry = Some(telemetry_from_campaign(&camp_info, None, false));
                }
            }

            let mut chosen: Option<StreamerChannel> = None;
            let mut chosen_uncompleted_ids: Vec<String> = Vec::new();
            let mut found_live_streamer_with_only_completed = false;

            if !priority_streamers.is_empty() {
                // If priority streamers are specified, ONLY check them. Never fall back to game directory.
                for p_login in &priority_streamers {
                    let p_lower = p_login.trim().to_lowercase();
                    if streamer_blacklist.contains_key(&p_lower) {
                        continue;
                    }
                    if let Ok(Some(channel)) = gql.fetch_streamer_by_login(&account.auth_token, p_login).await {
                        if !is_matching_game(channel.game_name.as_deref(), &target_game) {
                            debug!(
                                "[{}] Skipping priority streamer {}: currently in '{}' (target: '{}')",
                                acc_tag,
                                channel.login,
                                channel.game_name.as_deref().unwrap_or("none"),
                                target_game
                            );
                            continue;
                        }
                        let camp_ids = gql.fetch_channel_drop_campaigns(&account.auth_token, &channel.id, &target_game).await;
                        if !camp_ids.is_empty() {
                            let uncompleted: Vec<String> = camp_ids
                                .into_iter()
                                .filter(|id| !completed_campaign_ids.contains(id))
                                .collect();
                            if !uncompleted.is_empty() {
                                info!("[{}] Selected priority drops streamer: {} (Channel ID: {})", acc_tag, channel.login, channel.id);
                                chosen = Some(channel);
                                chosen_uncompleted_ids = uncompleted;
                                break;
                            } else {
                                found_live_streamer_with_only_completed = true;
                            }
                        }
                    }
                }
            } else {
                // ONLY when priority_streamers is EMPTY: search directory / leaderboard
                if !completed_sent {
                    info!("[{}] No priority streamers configured. Searching game directory for live streamers with drops in '{}'...", acc_tag, target_game);
                }
                match gql.fetch_streamers_for_game(&account.auth_token, &target_game).await {
                    Ok(streamers) if !streamers.is_empty() => {
                        for s in &streamers {
                            let s_lower = s.login.trim().to_lowercase();
                            if streamer_blacklist.contains_key(&s_lower) {
                                continue;
                            }
                            let camp_ids = gql.fetch_channel_drop_campaigns(&account.auth_token, &s.id, &target_game).await;
                            if !camp_ids.is_empty() {
                                let uncompleted: Vec<String> = camp_ids
                                    .into_iter()
                                    .filter(|id| !completed_campaign_ids.contains(id))
                                    .collect();
                                if !uncompleted.is_empty() {
                                    chosen = Some(s.clone());
                                    chosen_uncompleted_ids = uncompleted;
                                    break;
                                } else {
                                    found_live_streamer_with_only_completed = true;
                                }
                            }
                        }
                        if let Some(c) = &chosen {
                            info!("[{}] Selected verified drops streamer: {} (Channel ID: {})", acc_tag, c.login, c.id);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!("[{}] Error searching streamers for '{}': {}. Retrying in 60s...", acc_tag, target_game, err);
                    }
                }
            }

            if chosen.is_none() {
                let all_currently_completed = !inv_has_uncompleted
                    && (completed_sent || inv_all_done || (found_live_streamer_with_only_completed && !completed_campaign_ids.is_empty()));

                if all_currently_completed {
                    if !completed_sent {
                        info!("[{}] All currently available campaigns for '{}' are 100% completed! Entering 60s check loop.", acc_tag, target_game);
                    } else {
                        debug!("[{}] Still completed for '{}'. Next campaign check in 60s...", acc_tag, target_game);
                    }

                    if let Some(tx) = &status_tx {
                        let (camp_w, camp_t, drop_n) = last_telemetry
                            .as_ref()
                            .map(|t| (t.campaign_watched, t.campaign_total, t.drop_name.clone()))
                            .unwrap_or((0, 0, "Completed".to_string()));
                        let _ = tx.send(AccountRuntimeStatus {
                            login: acc_tag.clone(),
                            state: "COMPLETED".to_string(),
                            current_game: target_game.clone(),
                            current_channel: "-".to_string(),
                            drop_name: drop_n,
                            progress_minutes: camp_w,
                            required_minutes: camp_t,
                            percent: 100.0,
                            spade_count: total_spades,
                            hls_segments_checked: total_hls_segments,
                        }).await;
                    }

                    emit_idle_telemetry(&event_tx, &last_telemetry, &job_id, &account_id, &acc_tag, &target_game, true).await;

                    if !completed_sent {
                        completed_sent = true;
                        if let Some(tx) = &event_tx {
                            let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                            let _ = tx.send(IpcEvent::ContainerEvent {
                                job_id: job_id.clone(),
                                container_id: cid,
                                event: "completed".to_string(),
                                status: "completed".to_string(),
                                error: None,
                            }).await;
                        }
                    }
                } else {
                    if !priority_streamers.is_empty() {
                        warn!("[{}] None of priority streamers {:?} are available/live with uncompleted drops for '{}'. Retrying in 60s...", acc_tag, priority_streamers, target_game);
                    } else {
                        info!("[{}] No live streamers with uncompleted drops found for game '{}'. Retrying in 60s...", acc_tag, target_game);
                    }
                    emit_idle_telemetry(&event_tx, &last_telemetry, &job_id, &account_id, &acc_tag, &target_game, false).await;
                }

                if interruptible_sleep(&cancel_token, 60).await {
                    break;
                }
                continue;
            }

            let chosen = chosen.unwrap();

            // Resolve playback token
            match gql.fetch_playback_token(&account.auth_token, &chosen.login).await {
                Ok(pt) => {
                    match hls.resolve_media_playlist(&chosen.login, &pt.signature, &pt.value).await {
                        Ok(_) => {
                            info!("[{}] HLS media playlist resolved for {}", acc_tag, chosen.login);
                            let chosen_channel = chosen.login.clone();
                            current_streamer = Some(chosen);
                            active_channel_campaign_ids = chosen_uncompleted_ids.into_iter().collect();
                            new_camp_wait_ticks = 0;

                            let has_unseen_channel_camp = active_channel_campaign_ids
                                .iter()
                                .any(|id| !completed_campaign_ids.contains(id));

                            let mut init_camp_name = format!("{} Drop", target_game);
                            let mut init_drop_name = "Connecting...".to_string();
                            let mut init_drop_watched = 0;
                            let mut init_drop_required = 60;
                            let mut init_camp_watched = 0;
                            let mut init_camp_total = 60;
                            let mut init_pct = 0.0;
                            let mut init_drop_idx = 1;
                            let mut init_drop_tot = 1;
                            let mut init_completed = false;
                            let mut init_claimed_drops = None;

                            if let Ok(Some(camp_info)) = gql.fetch_inventory_campaign_progress(&account.auth_token, &target_game, Some(chosen_channel.as_str())).await {
                                for cid in &camp_info.completed_campaign_ids {
                                    completed_campaign_ids.insert(cid.clone());
                                }
                                if !camp_info.earned_drops.is_empty() {
                                    init_claimed_drops = Some(camp_info.earned_drops.clone());
                                }
                                let still_unseen_new_camp = active_channel_campaign_ids
                                    .iter()
                                    .any(|id| !completed_campaign_ids.contains(id));

                                if camp_info.is_completed && still_unseen_new_camp {
                                    init_drop_name = "Starting new campaign...".to_string();
                                    info!("[{}] Joined {} for new campaign (waiting for initial Twitch progress).", acc_tag, chosen_channel);
                                } else {
                                    init_camp_name = camp_info.campaign_name;
                                    init_drop_name = camp_info.drop_name;
                                    init_drop_watched = camp_info.drop_watched;
                                    init_drop_required = camp_info.drop_required;
                                    init_camp_watched = camp_info.campaign_watched;
                                    init_camp_total = camp_info.campaign_total;
                                    init_pct = camp_info.campaign_percentage as f32;
                                    init_drop_idx = camp_info.drop_index;
                                    init_drop_tot = camp_info.drop_total;
                                    init_completed = camp_info.is_completed;
                                    info!(
                                        "[{}] Initial Progress: {} (Drop {}/{}) | {}/{} mins (Campaign: {}/{} mins, {:.1}%)",
                                        acc_tag, init_drop_name, init_drop_idx, init_drop_tot, init_drop_watched, init_drop_required, init_camp_watched, init_camp_total, init_pct
                                    );
                                }
                            } else if !has_unseen_channel_camp {
                                if let Ok(Some(session)) = gql.fetch_current_session(&account.auth_token, &chosen_channel).await {
                                    init_drop_watched = session.current_minutes_watched;
                                    init_drop_required = session.required_minutes_watched;
                                    init_camp_watched = init_drop_watched;
                                    init_camp_total = init_drop_required;
                                    if init_drop_required > 0 {
                                        init_pct = (init_drop_watched as f32 / init_drop_required as f32) * 100.0;
                                    }
                                    init_drop_name = format!("{} Drop", session.game_name.as_deref().unwrap_or(&target_game));
                                    init_camp_name = init_drop_name.clone();
                                    info!(
                                        "[{}] Initial Session Progress: {} | {}/{} mins ({:.1}%)",
                                        acc_tag, init_drop_name, init_drop_watched, init_drop_required, init_pct
                                    );
                                }
                            }

                            completed_sent = false;

                            // Send immediate FARMING status with real starting drop progress
                            if let Some(tx) = &status_tx {
                                let _ = tx.send(AccountRuntimeStatus {
                                    login: acc_tag.clone(),
                                    state: "FARMING".to_string(),
                                    current_game: target_game.clone(),
                                    current_channel: chosen_channel.clone(),
                                    drop_name: init_drop_name.clone(),
                                    progress_minutes: init_camp_watched,
                                    required_minutes: init_camp_total,
                                    percent: init_pct,
                                    spade_count: 0,
                                    hls_segments_checked: 0,
                                }).await;
                            }

                            let payload = TelemetryPayload {
                                campaign_name: init_camp_name,
                                current_drop: init_drop_name.clone(),
                                drop_name: init_drop_name,
                                current_minutes: init_drop_watched,
                                required_minutes: init_drop_required,
                                drop_watched: init_drop_watched,
                                drop_required: init_drop_required,
                                campaign_watched: init_camp_watched,
                                campaign_total: init_camp_total,
                                campaign_percentage: init_pct as i32,
                                drop_index: init_drop_idx,
                                drop_total: init_drop_tot,
                                active_streamer: Some(chosen_channel),
                                is_actively_watching: true,
                                is_completed: init_completed,
                                claimed_drops: init_claimed_drops,
                            };
                            last_telemetry = Some(payload.clone());

                            if let Some(tx) = &event_tx {
                                let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
                                let _ = tx.send(IpcEvent::ContainerEvent {
                                    job_id: job_id.clone(),
                                    container_id: cid.clone(),
                                    event: "spawned".to_string(),
                                    status: "running".to_string(),
                                    error: None,
                                }).await;
                                let _ = tx.send(IpcEvent::TelemetryUpdate {
                                    job_id: job_id.clone(),
                                    account_id: account_id.clone(),
                                    account_login: acc_tag.clone(),
                                    game: target_game.clone(),
                                    container_id: cid,
                                    telemetry: payload,
                                }).await;
                            }
                        }
                        Err(err) => {
                            warn!("[{}] Failed to resolve HLS playlist for {}: {}. Rotating streamer...", acc_tag, chosen.login, err);
                            streamer_blacklist.insert(chosen.login.to_lowercase(), std::time::Instant::now());
                            if interruptible_sleep(&cancel_token, 2).await {
                                break;
                            }
                            continue;
                        }
                    }
                }
                Err(err) => {
                    warn!("[{}] Playback token rejected for {}: {}. Rotating streamer...", acc_tag, chosen.login, err);
                    streamer_blacklist.insert(chosen.login.to_lowercase(), std::time::Instant::now());
                    if interruptible_sleep(&cancel_token, 2).await {
                        break;
                    }
                    continue;
                }
            }
        }

        let streamer = current_streamer.as_ref().unwrap().clone();

        // Single watch cycle: 50 seconds
        // Every 10 seconds: HLS segment poll
        let mut hls_err_count = 0;
        for _ in 0..5 {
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
                        warn!("[{}] Streamer '{}' HLS stream ended or unreachable. Rotating...", acc_tag, streamer.login);
                        streamer_blacklist.insert(streamer.login.to_lowercase(), std::time::Instant::now());
                        current_streamer = None;
                        break;
                    }
                }
            }

            if interruptible_sleep(&cancel_token, 10).await {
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
        match spade.send_minute_watched(&account.auth_token, &user_id, &streamer.id, bcast_id).await {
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

        // Check drop progress via GQL InventoryQuery (with fallback to current_session)
        let mut drop_title = "-".to_string();
        let mut camp_name = format!("{} Drop", target_game);
        let mut cur_drop_watched = 0;
        let mut cur_drop_required = 60;
        let mut cur_camp_watched = 0;
        let mut cur_camp_total = 60;
        let mut cur_drop_idx = 1;
        let mut cur_drop_tot = 1;
        let mut camp_pct = 0.0;
        let mut is_done = false;
        let mut cur_claimed_drops = None;

        if let Ok(Some(camp_info)) = gql.fetch_inventory_campaign_progress(&account.auth_token, &target_game, current_streamer.as_ref().map(|s| s.login.as_str())).await {
            for cid in &camp_info.completed_campaign_ids {
                completed_campaign_ids.insert(cid.clone());
            }
            if !camp_info.earned_drops.is_empty() {
                cur_claimed_drops = Some(camp_info.earned_drops.clone());
            }

            let has_unseen_channel_camp = active_channel_campaign_ids
                .iter()
                .any(|id| !completed_campaign_ids.contains(id));

            if camp_info.is_completed && has_unseen_channel_camp {
                new_camp_wait_ticks += 1;
                camp_name = format!("{} Drop", target_game);
                drop_title = "Starting new campaign...".to_string();
                is_done = false;
                if new_camp_wait_ticks <= 10 {
                    info!(
                        "[{}] Waiting for new campaign progress to appear in Twitch inventory ({}/10) | HLS segs: {} | Spades: {}",
                        acc_tag, new_camp_wait_ticks, total_hls_segments, total_spades
                    );
                } else {
                    warn!(
                        "[{}] New campaign did not appear in inventory after 10 ticks on {}. Rotating streamer without marking campaign completed...",
                        acc_tag, streamer.login
                    );
                    streamer_blacklist.insert(streamer.login.to_lowercase(), std::time::Instant::now());
                    current_streamer = None;
                    new_camp_wait_ticks = 0;
                }
            } else {
                if !camp_info.is_completed {
                    new_camp_wait_ticks = 0;
                }
                camp_name = camp_info.campaign_name;
                drop_title = camp_info.drop_name;
                cur_drop_watched = camp_info.drop_watched;
                cur_drop_required = camp_info.drop_required;
                cur_camp_watched = camp_info.campaign_watched;
                cur_camp_total = camp_info.campaign_total;
                cur_drop_idx = camp_info.drop_index;
                cur_drop_tot = camp_info.drop_total;
                camp_pct = camp_info.campaign_percentage as f32;
                is_done = camp_info.is_completed;

                info!(
                    "[{}] Progress: {} (Drop {}/{}) | {}/{} mins (Campaign: {}/{} mins, {:.1}%) | HLS segs: {} | Spades: {}",
                    acc_tag, drop_title, cur_drop_idx, cur_drop_tot, cur_drop_watched, cur_drop_required, cur_camp_watched, cur_camp_total, camp_pct, total_hls_segments, total_spades
                );

                // RULE: NEVER CLAIM DROPS!
                if is_done {
                    if !camp_info.campaign_id.is_empty() {
                        completed_campaign_ids.insert(camp_info.campaign_id);
                    }
                    info!(
                        "[{}] Campaign '{}' reached 100% ({}/{} mins)! Leaving UNCLAIMED and switching to 60s check loop.",
                        acc_tag, camp_name, cur_camp_watched, cur_camp_total
                    );
                    current_streamer = None;
                }
            }
        } else {
            match gql.fetch_current_session(&account.auth_token, &streamer.login).await {
                Ok(Some(session)) => {
                    let sess_game = session.game_name.as_deref().unwrap_or("").trim().to_lowercase();
                    let tgt_game = target_game.trim().to_lowercase();
                    let game_matches = sess_game.is_empty() || sess_game.contains(&tgt_game) || tgt_game.contains(&sess_game);

                    if game_matches {
                        cur_drop_watched = session.current_minutes_watched;
                        cur_drop_required = session.required_minutes_watched;
                        cur_camp_watched = cur_drop_watched;
                        cur_camp_total = cur_drop_required;

                        if cur_drop_required > 0 {
                            camp_pct = (cur_drop_watched as f32 / cur_drop_required as f32) * 100.0;
                        }

                        drop_title = format!("{} Drop", session.game_name.as_deref().unwrap_or(&target_game));
                        camp_name = drop_title.clone();
                        // Never mark an entire campaign completed from single-drop current_session fallback
                        is_done = false;

                        info!(
                            "[{}] Progress: {} | {}/{} mins ({:.1}%) | HLS segs: {} | Spades: {}",
                            acc_tag, drop_title, cur_drop_watched, cur_drop_required, camp_pct, total_hls_segments, total_spades
                        );
                    } else {
                        debug!(
                            "[{}] Ignoring unrelated current_session game '{}' (target: '{}')",
                            acc_tag, sess_game, target_game
                        );
                    }
                }
                Ok(None) => {
                    debug!("[{}] No current drop session returned for {}", acc_tag, streamer.login);
                }
                Err(err) => {
                    debug!("[{}] Error fetching drop progress: {}", acc_tag, err);
                }
            }
        }

        // Verify streamer is still live and hasn't changed game/category (only if still watching)
        if current_streamer.is_some() {
            match gql.fetch_streamer_by_login(&account.auth_token, &streamer.login).await {
                Ok(Some(live_info)) => {
                    if !is_matching_game(live_info.game_name.as_deref(), &target_game) {
                        warn!(
                            "[{}] Streamer '{}' switched game to '{}' (target: '{}'). Leaving channel...",
                            acc_tag,
                            streamer.login,
                            live_info.game_name.as_deref().unwrap_or("none"),
                            target_game
                        );
                        current_streamer = None;
                    }
                }
                Ok(None) => {
                    warn!("[{}] Streamer '{}' went OFFLINE. Leaving channel...", acc_tag, streamer.login);
                    current_streamer = None;
                }
                Err(err) => {
                    debug!("[{}] Failed to verify live status for {}: {}", acc_tag, streamer.login, err);
                }
            }
        }

        let is_still_watching = current_streamer.is_some() && !is_done;

        // Send status snapshot for UI
        if let Some(tx) = &status_tx {
            let _ = tx.send(AccountRuntimeStatus {
                login: acc_tag.clone(),
                state: if is_done { "COMPLETED".to_string() } else { "FARMING".to_string() },
                current_game: target_game.clone(),
                current_channel: if is_still_watching { streamer.login.clone() } else { "-".to_string() },
                drop_name: drop_title.clone(),
                progress_minutes: cur_camp_watched,
                required_minutes: cur_camp_total,
                percent: camp_pct,
                spade_count: total_spades,
                hls_segments_checked: total_hls_segments,
            }).await;
        }

        // Send real-time telemetry to IPC stream
        let payload = TelemetryPayload {
            campaign_name: camp_name,
            current_drop: drop_title.clone(),
            drop_name: drop_title,
            current_minutes: cur_drop_watched,
            required_minutes: cur_drop_required,
            drop_watched: cur_drop_watched,
            drop_required: cur_drop_required,
            campaign_watched: cur_camp_watched,
            campaign_total: cur_camp_total,
            campaign_percentage: camp_pct as i32,
            drop_index: cur_drop_idx,
            drop_total: cur_drop_tot,
            active_streamer: if is_still_watching { Some(streamer.login.clone()) } else { None },
            is_actively_watching: is_still_watching,
            is_completed: is_done,
            claimed_drops: cur_claimed_drops,
        };
        last_telemetry = Some(payload.clone());

        if let Some(tx) = &event_tx {
            let cid = format!("proc_{}", &job_id[..8.min(job_id.len())]);
            let _ = tx.send(IpcEvent::TelemetryUpdate {
                job_id: job_id.clone(),
                account_id: account_id.clone(),
                account_login: acc_tag.clone(),
                game: target_game.clone(),
                container_id: cid.clone(),
                telemetry: payload,
            }).await;

            if is_done && !completed_sent {
                completed_sent = true;
                let _ = tx.send(IpcEvent::ContainerEvent {
                    job_id: job_id.clone(),
                    container_id: cid,
                    event: "completed".to_string(),
                    status: "completed".to_string(),
                    error: None,
                }).await;
            } else if !is_done && completed_sent {
                completed_sent = false;
                let _ = tx.send(IpcEvent::ContainerEvent {
                    job_id: job_id.clone(),
                    container_id: cid,
                    event: "spawned".to_string(),
                    status: "running".to_string(),
                    error: None,
                }).await;
            }
        }
    }

    info!("[{}] Account worker stopped cleanly.", acc_tag);
}
