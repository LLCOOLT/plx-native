//! **Live TV's half of the loop**: what the Live TV page and the player's live banner ask for
//! (`LiveTvReq`), performed with the playback session, the adapter and the navigation a screen may
//! not name (§2.1).
//!
//! A TUNE is three steps, the middle one on a worker:
//!
//! 1. Stop whatever is playing (a film, or the previous channel — closing its connection first, so
//!    Tunarr can hand the transcode to the next viewer or keep it warm for a quick zap back), mark
//!    the session as this channel TUNING (`route::set_live_tuning`), and put the player on screen
//!    with the banner saying so.
//! 2. Probe the channel's stream (`plx_media::live::probe`): its codecs and frame rate, which the
//!    Load payload must declare.
//! 3. When the probe lands — and only if the session is still on that channel — install the
//!    channel as the playback (`route::install_live_stream`) and start the engine. A failed probe
//!    leaves the banner saying the channel is unavailable, and OK retries.
//!
//! **Direct play.** Before step 2, a Tunarr channel is asked what it airs now
//! (`plx_data::livetv::native`, on a worker). When Tunarr names the Plex item and this profile
//! reaches its server, the programme's own file plays from where the channel is in it, quietly and
//! under the Live TV session, exactly as a virtual channel's programme plays (below) — no
//! transcode, the file's own tracks, and Playback > Direct Play applies to it. The channel moves on
//! when the item ends, or when the playback reaches the point the schedule cuts it. Anything else —
//! upstream Tunarr, filler, a local file, a server out of reach, or a direct playback that failed —
//! plays Tunarr's stream through steps 2 and 3. Filler or a local file followed by a Plex item is
//! re-tuned when it ends, so the next programme plays directly.
//!
//! A live stream that ENDS (Tunarr restarted, the network dropped) is re-tuned rather than left,
//! a bounded number of times; an engine failure is retried the same way before the failure
//! read-out is allowed to stand.
//!
//! A **virtual channel** (`plxvc:`, `plx_data::vchannel`) has no stream to probe: step 2 reads
//! what its timeline airs right now and plays that library item from the moment the channel is
//! at (`route::request_play_channel` — quiet, so nothing reaches the profile's history), under
//! the same Live TV session, so the banner, CH▲/▼, the surf list and *last channel* all work. A
//! programme that ends is the channel moving on: it is tuned again at once, which plays the next
//! one. A pause falls behind live; tuning the channel again is *Jump to live*.

use super::bridge::{self, AppHost};
use super::App;
use plx_machine::machine::{InputOwner, MachineId};
use plx_data::livetv::native;
use plx_media::live::{LiveSession, ProbeError, StreamFacts};
use plx_screens::registry::{AppArg, HomeTab, LiveTvReq};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

/// How many times a dropped or failed channel is re-tuned on its own before the viewer is asked.
const AUTO_RETRIES: u32 = 3;
/// The wait before each automatic re-tune, in frame-clock ms.
const RETRY_DELAY_MS: u32 = 2_000;

struct Pending {
    /// Which tune this probe belongs to; a newer tune supersedes it.
    epoch: u64,
    url: String,
    rx: Receiver<Result<StreamFacts, ProbeError>>,
}

/// Tunarr asked what a channel airs, so its programme can play directly.
struct Asking {
    epoch: u64,
    url: String,
    rx: Receiver<native::Outcome>,
}

/// The tuner: the probe in flight, and the automatic re-tune schedule.
#[derive(Default)]
pub(crate) struct LiveTuner {
    epoch: u64,
    pending: Option<Pending>,
    /// Automatic re-tunes spent on the current channel since it last played.
    retries: u32,
    /// When to re-tune on our own (frame-clock ms), if anything is owed.
    retry_at: Option<u32>,
    /// What each channel's probe found, by stream URL, so tuning a channel again starts it at once
    /// instead of reading seconds of its stream first. Tunarr encodes every channel to its one
    /// transcode configuration, so the answer holds; a re-tune after a failure probes afresh.
    known: std::collections::HashMap<String, StreamFacts>,
    asking: Option<Asking>,
    /// While a programme plays directly: the item position (ns) at which the channel's schedule
    /// cuts it, after which the channel has moved on and is tuned again.
    item_end_ns: Option<i64>,
    /// While Tunarr's stream plays something that cannot be played directly (filler, a local file)
    /// and a Plex item follows: when to tune again (wall ms), to play that one directly.
    direct_at_ms: Option<i64>,
    /// Channels (by stream URL) whose direct playback failed this run: they play Tunarr's stream.
    direct_failed: std::collections::HashSet<String>,
}

/// The declaration a tune of `url` may start with, skipping the probe: one already measured,
/// unless this is a re-tune after a failure (`retries > 0`), which must not trust it.
fn known_facts(known: &std::collections::HashMap<String, StreamFacts>, url: &str, retries: u32) -> Option<StreamFacts> {
    (retries == 0).then(|| known.get(url).copied()).flatten()
}

/// Drain the Live TV requests the screens raised this frame.
pub(crate) fn requests(app: &mut App, now: u32) {
    for (source, request, ret) in app.bridge.take_livetv_reqs() {
        // Settings > Live TV comes from a page inside the Settings surface, whose inner stack is
        // not the container's entry; it only navigates, so it needs no owner check.
        if request == LiveTvReq::OpenSetup {
            bridge::dismiss_settings(&mut app.pages);
            open_page(&mut app.pages, &mut app.bridge, true);
            continue;
        }
        let MachineId::Instance(instance) = source else { continue };
        let Some(entry) = app.pages.nav.entry_of_instance(instance) else { continue };
        if app.pages.nav.input_owner() != Some(InputOwner::Entry(entry)) { continue; }
        match request {
            LiveTvReq::Tab(tab) => {
                if !app.bridge.search_tab_available(tab) || matches!(tab, HomeTab::LiveTv) { continue; }
                match tab {
                    HomeTab::Home => bridge::nav_home_pill(&mut app.pages, &mut app.bridge, Some(ret)),
                    other => bridge::nav_tab(&mut app.pages, &mut app.bridge, other, None, Some(ret)),
                }
            }
            LiveTvReq::Account => bridge::open_account_menu(&mut app.pages),
            LiveTvReq::Back => bridge::nav_tab(&mut app.pages, &mut app.bridge, HomeTab::Home, None, Some(ret)),
            LiveTvReq::Tune { index } => {
                let lineup = Arc::clone(app.bridge.livetv_view().lineup());
                if index < lineup.len() {
                    let previous = plx_media::route::live(&app.player.session).map(|l| l.index).filter(|&p| p != index);
                    tune(app, lineup, index, previous, now);
                }
            }
            LiveTvReq::Step(delta) => {
                let Some(live) = plx_media::route::live(&app.player.session).cloned() else { continue };
                if let Some(next) = live.lineup.step(live.index, delta) {
                    tune(app, Arc::clone(&live.lineup), next, Some(live.index), now);
                }
            }
            LiveTvReq::Previous => {
                let Some(live) = plx_media::route::live(&app.player.session).cloned() else { continue };
                if let Some(prev) = live.previous.filter(|&p| p < live.lineup.len()) {
                    tune(app, Arc::clone(&live.lineup), prev, Some(live.index), now);
                }
            }
            LiveTvReq::Typed(number) => {
                let Some(live) = plx_media::route::live(&app.player.session).cloned() else { continue };
                if let Some(index) = live.lineup.index_for_typed(&number) {
                    if index != live.index {
                        tune(app, Arc::clone(&live.lineup), index, Some(live.index), now);
                    }
                }
            }
            LiveTvReq::Detail { sid, rk } => {
                let hit = plx_data::livetv::plexmatch::Hit { sid, rk };
                if !app.bridge.livetv_view().knows_match(&hit) { continue; }
                let arg = AppArg::Content(plx_screens::registry::ContentArg::Detail { sid: hit.sid, rk: hit.rk });
                bridge::nav_push_with_return(&mut app.pages, arg, ret);
            }
            LiveTvReq::Retry => retry(app, now),
            LiveTvReq::OpenSetup => {}
        }
    }
}

/// Tune the channel numbered `number` in the loaded guide — OK on Home's On Now card
/// (`HomeReq::Tune`). A number the guide no longer lists (it reloaded under the card) does nothing.
pub(crate) fn tune_number(app: &mut App, number: &str, now: u32) {
    let lineup = Arc::clone(app.bridge.livetv_view().lineup());
    let Some(index) = lineup.index_of_number(number) else { return };
    let previous = plx_media::route::live(&app.player.session).map(|l| l.index).filter(|&p| p != index);
    tune(app, lineup, index, previous, now);
}

/// Tune the playing channel again — the failure read-out's *Try again* and the banner's OK on a
/// failed tune.
pub(crate) fn retry(app: &mut App, now: u32) {
    let Some(live) = plx_media::route::live(&app.player.session).cloned() else { return };
    app.livetv.retries = 0;
    if let Some(ch) = live.channel() {
        app.livetv.known.remove(&ch.url);
    }
    tune(app, live.lineup, live.index, live.previous, now);
}

fn tune(app: &mut App, lineup: Arc<plx_data::livetv::guide::Lineup>, index: usize, previous: Option<usize>, now: u32) {
    let Some(channel) = lineup.channels.get(index) else { return };
    let url = channel.url.clone();
    let virtual_playlist = plx_data::livetv::virtual_playlist(&url).map(str::to_owned);
    plx_base::eventlog::log(&format!("livetv: tune channel={} index={index}", channel.number));
    // Step 1: stop what plays, and show the channel tuning.
    super::content::halt_preview_now(&mut app.player.session, &mut app.adapters.player);
    plx_media::route::cancel_play(&mut app.player.session);
    super::playback::close_player_overlays(&mut app.pages);
    plx_media::player::stop_bufferfeed(&mut app.player.session, &mut app.adapters.player);
    plx_media::player::report::clear_error_trace();
    let session = LiveSession::tuning(lineup, index, previous);
    plx_media::route::set_live_tuning(&mut app.player.session, session);
    let in_player = app.route() == AppArg::Player;
    if in_player {
        if let Some(player) = bridge::player_mut(&mut app.pages) {
            player.hud.dismissed = false;
            player.hud.extend(now, plx_screens::player::LIVE_BANNER_MS);
            player.publish();
        }
    } else {
        super::playback::enter_player(&mut app.pages, &mut app.bridge, super::playback::Origin::Here, None);
        app.bridge.seed_player_hud(plx_screens::player::LIVE_BANNER_MS);
    }
    plx_media::player::lifecycle::set_paused(false);
    app.livetv.epoch += 1;
    app.livetv.retry_at = None;
    app.livetv.pending = None;
    app.livetv.asking = None;
    app.livetv.item_end_ns = None;
    app.livetv.direct_at_ms = None;
    if let Some(playlist) = virtual_playlist {
        tune_virtual(app, &playlist, now);
        plx_machine::idle::invalidate();
        return;
    }
    // Ask Tunarr what airs, to play it directly when it can be.
    if native::channel_id_of(&url).is_some() && !app.livetv.direct_failed.contains(&url) {
        let (tx, rx) = mpsc::channel();
        let ask_url = url.clone();
        let spawned = plx_base::task::spawn_small("livetv-native", move || {
            let _ = tx.send(native::resolve(&ask_url));
            plx_machine::idle::wake();
        });
        if spawned {
            app.livetv.asking = Some(Asking { epoch: app.livetv.epoch, url, rx });
            plx_machine::idle::invalidate();
            return;
        }
    }
    tune_stream(app, url);
}

/// Steps 2 and 3 for Tunarr's stream.
fn tune_stream(app: &mut App, url: String) {
    // A channel measured before starts at once.
    if let Some(facts) = known_facts(&app.livetv.known, &url, app.livetv.retries) {
        app.livetv.pending = None;
        start(app, url, facts);
        return;
    }
    app.livetv.known.remove(&url);
    // Step 2: probe on a worker.
    let (tx, rx) = mpsc::channel();
    let probe_url = url.clone();
    let spawned = plx_base::task::spawn_small("livetv-probe", move || {
        let _ = tx.send(plx_media::live::probe(&probe_url));
        plx_machine::idle::wake();
    });
    if spawned {
        app.livetv.pending = Some(Pending { epoch: app.livetv.epoch, url, rx });
    } else {
        // No worker: play with Tunarr's default declaration rather than not at all.
        start(app, url, StreamFacts::TUNARR_DEFAULT);
    }
    plx_machine::idle::invalidate();
}

/// Steps 2 and 3 for a virtual channel: what its timeline airs now, played from where the channel
/// is in it. A channel whose timeline is not built yet (the store is still reading its programmes)
/// is retried shortly, like a probe that failed.
fn tune_virtual(app: &mut App, playlist: &str, now: u32) {
    let wall = plx_base::wallclock::now_ms();
    let airing = {
        let view = app.bridge.livetv_view();
        view.virtuals()
            .channel(playlist)
            .and_then(|vc| vc.schedule.as_ref())
            .and_then(|s| s.at(wall).map(|slot| (slot, s.programs()[slot.program].clone())))
    };
    let Some((slot, programme)) = airing else {
        plx_base::eventlog::log(&format!("livetv: virtual channel {playlist} has no timeline yet"));
        fail(app);
        schedule_retry(app, now);
        return;
    };
    let offset_ms = (wall - slot.start_ms).max(0);
    if !play_item(app, &programme, offset_ms, false) {
        fail(app);
        schedule_retry(app, now);
    }
}

/// Play a library item as the channel's programme, from `offset_ms` into it: a virtual channel's,
/// or (`direct`) a Tunarr channel's played from its Plex server. Quiet
/// (`route::request_play_channel`), under the Live TV session the tune installed. `false` when the
/// playback could not even be requested.
fn play_item(app: &mut App, programme: &plx_data::vchannel::schedule::Program, offset_ms: i64, direct: bool) -> bool {
    let Some(mut session) = plx_media::route::live(&app.player.session).cloned() else { return false };
    session.facts = Some(StreamFacts::TUNARR_DEFAULT);
    session.failed = false;
    session.direct = direct;
    session.airing_start_ms = Some(plx_base::wallclock::now_ms() - offset_ms);
    plx_media::route::set_live_tuning(&mut app.player.session, session);
    let offset_ns = offset_ms.max(0) * 1_000_000;
    let (title, ctx) = virtual_titles(programme);
    plx_base::eventlog::log(&format!(
        "livetv: {} tune rk={} offset={}s", if direct { "direct" } else { "virtual" }, programme.rk, offset_ns / 1_000_000_000
    ));
    let requested = plx_media::route::request_play_channel(
        &mut app.player.session,
        app.bridge.metadata_mut(),
        plx_plex::plex::ServerId::from_raw(programme.sid),
        &programme.rk,
        &programme.part,
        &programme.vcodec,
        &programme.acodec,
        &title,
        &ctx,
    );
    if !requested {
        return false;
    }
    super::playback::start_playback(
        &mut app.player.session,
        &mut app.adapters.player,
        offset_ns,
        super::playback::Origin::Here,
        plx_screens::player::LIVE_BANNER_MS,
        None,
        &mut app.pages,
        &mut app.bridge,
    );
    if let Some(channel) = plx_media::route::live(&app.player.session).and_then(|l| l.channel()) {
        plx_data::livetv::remember_channel(&channel.number);
    }
    true
}

/// Tunarr answered what a channel airs (`native::resolve`): play the programme directly, or the
/// stream, arming the timer that moves the channel on.
fn land_native(app: &mut App, url: String, outcome: native::Outcome) {
    match outcome {
        native::Outcome::Direct { program, offset_ms, end_ms } => {
            if play_item(app, &program, offset_ms, true) {
                app.livetv.item_end_ns = Some(end_ms * 1_000_000);
                plx_machine::idle::invalidate();
                return;
            }
            plx_base::eventlog::log("livetv: the direct playback could not be requested; playing Tunarr's stream");
            app.livetv.direct_failed.insert(url.clone());
            unmark_direct(app);
        }
        native::Outcome::Stream { until_ms } => {
            app.livetv.direct_at_ms = until_ms.map(|ms| plx_base::wallclock::now_ms() + ms);
        }
    }
    tune_stream(app, url);
}

/// The session back to Tunarr's stream: not direct, no item position.
fn unmark_direct(app: &mut App) {
    if let Some(mut session) = plx_media::route::live(&app.player.session).cloned() {
        session.direct = false;
        session.airing_start_ms = None;
        session.facts = None;
        plx_media::route::set_live_tuning(&mut app.player.session, session);
    }
}

/// The HUD's title and context line for a programme a channel plays as an item: the show and the episode
/// ("S2 · E5 · Title"), or the film and its year.
fn virtual_titles(p: &plx_data::vchannel::schedule::Program) -> (String, String) {
    if p.episode && !p.show_title.is_empty() {
        let code = p.episode_code();
        let ctx = [code.as_str(), p.title.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" \u{b7} ");
        (p.show_title.clone(), ctx)
    } else {
        (p.title.clone(), if p.year > 0 { p.year.to_string() } else { String::new() })
    }
}

/// Step 3: install the channel and start the engine.
fn start(app: &mut App, url: String, facts: StreamFacts) {
    let Some(mut session) = plx_media::route::live(&app.player.session).cloned() else { return };
    session.facts = Some(facts);
    session.failed = false;
    plx_base::eventlog::log(&format!(
        "livetv: start vcodec={} acodec={} fps={:.3}",
        facts.vcodec, facts.acodec, facts.fps
    ));
    if !plx_media::route::install_live_stream(&mut app.player.session, session, &url) {
        fail(app);
        return;
    }
    if !plx_media::player::start_bufferfeed(&mut app.player.session, &mut app.adapters.player) {
        plx_base::eventlog::log("livetv: the engine refused to start");
        fail(app);
        return;
    }
    plx_media::player::lifecycle::set_paused(false);
    if let Some(channel) = plx_media::route::live(&app.player.session).and_then(|l| l.channel()) {
        plx_data::livetv::remember_channel(&channel.number);
    }
    plx_machine::idle::invalidate();
}

fn fail(app: &mut App) {
    if let Some(mut session) = plx_media::route::live(&app.player.session).cloned() {
        session.failed = true;
        plx_media::route::set_live_tuning(&mut app.player.session, session);
    }
    plx_machine::idle::invalidate();
}

/// Once a frame: land Tunarr's answer and the probe, move a directly played channel on, and run the
/// automatic re-tune schedule.
pub(crate) fn pump(app: &mut App, now: u32) {
    if let Some(asking) = app.livetv.asking.as_ref() {
        match asking.rx.try_recv() {
            Ok(outcome) => {
                let Asking { epoch, url, .. } = app.livetv.asking.take().expect("checked above");
                if epoch == app.livetv.epoch && plx_media::route::live(&app.player.session).is_some() {
                    land_native(app, url, outcome);
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let Asking { epoch, url, .. } = app.livetv.asking.take().expect("checked above");
                if epoch == app.livetv.epoch && plx_media::route::live(&app.player.session).is_some() {
                    tune_stream(app, url);
                }
            }
        }
    }
    if let Some(pending) = app.livetv.pending.as_ref() {
        match pending.rx.try_recv() {
            Ok(result) => {
                let Pending { epoch, url, .. } = app.livetv.pending.take().expect("checked above");
                let current = epoch == app.livetv.epoch && plx_media::route::live(&app.player.session).is_some();
                if current {
                    match result {
                        Ok(facts) => {
                            app.livetv.known.insert(url.clone(), facts);
                            start(app, url, facts)
                        }
                        // A stream that answered but could not be read — the probe found no PMT in
                        // the bytes it got, say — may still play: try with the default declaration.
                        Err(ProbeError::NotPlayable(why)) => {
                            plx_base::eventlog::log(&format!("livetv: probe inconclusive ({why}); playing with the default declaration"));
                            start(app, url, StreamFacts::TUNARR_DEFAULT);
                        }
                        Err(e) => {
                            plx_base::eventlog::log(&format!("livetv: probe failed ({e})"));
                            fail(app);
                            schedule_retry(app, now);
                        }
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                app.livetv.pending = None;
                fail(app);
            }
        }
    }
    let Some(live) = plx_media::route::live(&app.player.session).cloned() else {
        app.livetv.retry_at = None;
        return;
    };
    // A channel that has shown a picture has proven itself: its retry budget is whole again.
    if live.facts.is_some() && plx_media::player::seen_frame() {
        app.livetv.retries = 0;
    }
    // An engine that failed on a live channel is re-tuned before the read-out is left standing. A
    // programme that failed to play directly is re-tuned onto Tunarr's stream instead, at once.
    if app.livetv.retry_at.is_none()
        && live.facts.is_some()
        && plx_appkit::player_hud::transport_hidden(&app.player.session)
    {
        if live.direct {
            if let Some(ch) = live.channel() {
                plx_base::eventlog::log("livetv: the direct playback failed; playing Tunarr's stream");
                app.livetv.direct_failed.insert(ch.url.clone());
            }
            app.livetv.retry_at = Some(now);
        } else {
            schedule_retry(app, now);
        }
    }
    // A programme played directly has reached the point the schedule cuts it, or filler on the
    // stream has ended before a programme that plays directly: the channel moves on, so tune it.
    let moved_on = !live.failed && channel_moved_on(
        live.direct,
        app.livetv.item_end_ns,
        app.livetv.direct_at_ms,
        plx_media::player::seen_frame(),
        plx_media::player::playpos_ns(),
        plx_base::wallclock::now_ms(),
    );
    if moved_on && app.livetv.retry_at.is_none() && app.route() == AppArg::Player {
        plx_base::eventlog::log("livetv: the channel moved on; tuning its next programme");
        plx_media::player::stop_bufferfeed(&mut app.player.session, &mut app.adapters.player);
        app.livetv.retries = 0;
        tune(app, live.lineup, live.index, live.previous, now);
        return;
    }
    if app.livetv.retry_at.is_some_and(|at| now.wrapping_sub(at) < u32::MAX / 2) {
        app.livetv.retry_at = None;
        if app.route() == AppArg::Player {
            plx_base::eventlog::log(&format!("livetv: automatic re-tune {}/{}", app.livetv.retries, AUTO_RETRIES));
            tune(app, live.lineup, live.index, live.previous, now);
        }
    }
}

/// Has the channel moved on from what plays? A programme played `direct`ly has when its item
/// reaches `item_end_ns` — once it shows a picture, for until then the position is the seek's, not
/// playback's. Tunarr's stream has when the wall clock reaches `direct_at_ms`, the end of filler
/// before a programme that plays directly.
fn channel_moved_on(direct: bool, item_end_ns: Option<i64>, direct_at_ms: Option<i64>, seen_frame: bool, playpos_ns: i64, wall_ms: i64) -> bool {
    match (direct, item_end_ns, direct_at_ms) {
        (true, Some(end), _) => seen_frame && playpos_ns >= end,
        (false, _, Some(at)) => wall_ms >= at,
        _ => false,
    }
}

fn schedule_retry(app: &mut App, now: u32) {
    if app.livetv.retries < AUTO_RETRIES {
        app.livetv.retries += 1;
        app.livetv.retry_at = Some(now.wrapping_add(RETRY_DELAY_MS));
    }
}

/// The live stream drained to its end: a channel does not end, so this is a dropped connection.
/// Re-tune it (bounded); when the budget is spent, leave the banner saying it is unavailable.
pub(crate) fn stream_ended(app: &mut App, now: u32) {
    // A programme the channel played as an item (a virtual channel's, or a Tunarr channel's played
    // directly) ended: the channel moves on to the next one, at once.
    if let Some(live) = plx_media::route::live(&app.player.session).cloned().filter(|l| l.plays_item()) {
        plx_base::eventlog::log("livetv: the programme ended; the virtual channel moves on");
        plx_media::player::stop_bufferfeed(&mut app.player.session, &mut app.adapters.player);
        app.livetv.retries = 0;
        tune(app, live.lineup, live.index, live.previous, now);
        return;
    }
    plx_base::eventlog::log("livetv: the stream ended; re-tuning");
    plx_media::player::stop_bufferfeed(&mut app.player.session, &mut app.adapters.player);
    if app.livetv.retries < AUTO_RETRIES {
        schedule_retry(app, now);
    } else {
        fail(app);
    }
}

/// Open the Live TV page on its channel studio, on the suggestion `id` (a Home Suggested Channels
/// card).
pub(crate) fn open_studio(app: &mut App, id: String) {
    bridge::nav_select_tab(&mut app.pages, AppArg::LiveTv);
    app.bridge.request_livetv_studio(id);
}

/// Open the Live TV page's channel studio making a channel from a show, season, collection or
/// playlist (the card menu's "Make a Channel"). `kind` is the row's catalog kind.
pub(crate) fn open_make(
    pages: &mut plx_ui::dispatch::Dispatcher<AppHost>,
    rig: &mut bridge::Bridge,
    rk: &str,
    kind: std::os::raw::c_int,
    title: &str,
) {
    use plx_data::vchannel::recipe::{Recipe, Source};
    let source = match kind {
        1 => Source::Show { rk: rk.to_owned() },
        2 => Source::Season { rk: rk.to_owned() },
        plx_data::pms::KIND_PLAYLIST => Source::Playlist { rk: rk.to_owned() },
        _ => Source::Collection { rk: rk.to_owned() },
    };
    let why = plx_platform::i18n::msg::livetv_studio_made_from(title);
    let recipe = Recipe::made(source, title, &why, plx_base::wallclock::now_ms());
    bridge::nav_select_tab(pages, AppArg::LiveTv);
    rig.request_livetv_make(recipe, why);
}

/// Open the Live TV page — on its setup face when asked (Settings > Live TV).
pub(crate) fn open_page(d: &mut plx_ui::dispatch::Dispatcher<AppHost>, rig: &mut bridge::Bridge, setup: bool) {
    bridge::nav_select_tab(d, AppArg::LiveTv);
    if setup {
        rig.request_livetv_setup();
    }
}

#[cfg(test)]
mod known_facts_tests {
    use super::*;

    /// A channel measured before skips its probe — unless the tune is a re-tune after a failure,
    /// when the stream may have changed under it.
    #[test]
    fn a_measured_channel_starts_without_its_probe_until_it_fails() {
        let url = "http://192.0.2.20:8000/stream/channels/1.ts";
        let facts = StreamFacts { vcodec: "h264", acodec: "aac", fps: 29.97, raster: (1920, 1080) };
        let mut known = std::collections::HashMap::new();
        assert_eq!(known_facts(&known, url, 0), None, "never measured: probe");
        known.insert(url.to_owned(), facts);
        assert_eq!(known_facts(&known, url, 0), Some(facts));
        assert_eq!(known_facts(&known, url, 1), None, "a re-tune after a failure probes afresh");
        assert_eq!(known_facts(&known, "http://192.0.2.20:8000/stream/channels/2.ts", 0), None);
    }
}

#[cfg(test)]
mod moved_on_tests {
    use super::channel_moved_on;

    const MIN: i64 = 60_000_000_000;

    /// A programme played directly moves on where the schedule cuts it, by the item's position, so
    /// a pause (behind live) still sees the whole of what the channel aired.
    #[test]
    fn a_direct_programme_moves_on_at_its_scheduled_end() {
        assert!(!channel_moved_on(true, Some(30 * MIN), None, true, 29 * MIN, i64::MAX));
        assert!(channel_moved_on(true, Some(30 * MIN), None, true, 30 * MIN, 0));
        assert!(!channel_moved_on(true, Some(30 * MIN), None, false, 30 * MIN, 0), "a seek in flight is not the end");
        assert!(!channel_moved_on(true, None, Some(0), true, 30 * MIN, 0), "a direct programme ignores the stream's timer");
    }

    /// Tunarr's stream is tuned again when the filler before a direct programme ends — and never
    /// when nothing direct follows.
    #[test]
    fn the_stream_moves_on_when_filler_before_a_plex_item_ends() {
        assert!(!channel_moved_on(false, None, Some(1_000), true, 0, 999));
        assert!(channel_moved_on(false, None, Some(1_000), false, 0, 1_000));
        assert!(!channel_moved_on(false, None, None, true, i64::MAX, i64::MAX));
    }
}

