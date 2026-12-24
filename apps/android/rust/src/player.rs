//! The player: one audio device, one queue, one decoder process at a time.
//!
//! Modelled on `tunante/src/player.rs`, minus everything that was really
//! about Slint. The important difference is who drives it: in mini a 500 ms
//! `slint::Timer` on the UI thread ticks the queue, saves the session and polls
//! for the end of a track, so all of it stops when the window does. Here
//! [`Player::tick`] is called by the foreground service instead, which is the
//! only thing on Android that is allowed to keep running while the screen is
//! off — and is required to, since Android 17 refuses background audio to an app
//! without one.

use std::time::{Duration, Instant};

/// How often the foreground service calls [`Player::tick`].
///
/// The sleep timer counts in these, so it has to agree with the service. Named
/// here rather than passed in so the two cannot drift apart silently.
pub const TICK_MS: u64 = 500;

use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player as RodioPlayer, Source};
use tunante_core::db::models::Track;
use tunante_core::{PlayClock, PlayQueue, RepeatMode, SleepTimer};
use tunante_helper::PipeSource;
use tunante_net::cache::{Lease, NetCache, Prepared, TicketStatus};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Next,
    Prev,
}

/// A remote track being downloaded (`id: Some`) or, when nothing playable
/// was found, a dormant placeholder that keeps the asked track and position
/// until Play retries. See docs/network-folder-plan.md §2.7.
struct Ticket {
    id: Option<u64>,
    track: Track,
    autoplay: bool,
    start_ms: u64,
    dir: Dir,
}

struct SkipRun {
    count: usize,
    snapshot: PlayQueue,
    origin: Track,
    origin_ms: u64,
}

pub struct Player {
    _device: MixerDeviceSink,
    player: RodioPlayer,
    queue: PlayQueue,
    volume: f32,
    /// Where the track is. Wall-clock, because the decoder pipe carries no
    /// timing of its own — see `tunante_core::clock`, which is where the rules
    /// about seeking a paused track live and are tested.
    clock: PlayClock,
    duration_ms: u64,
    /// rodio reports an empty player for a moment after a source is appended,
    /// before the mixer starts pulling. Without a grace period the end-of-track
    /// check fires immediately and the queue runs away.
    appended_at: Instant,
    has_source: bool,
    loops: u32,
    fade_ms: u64,
    /// A user-facing intention, not an audio concern: "stop in twenty minutes"
    /// survives skipping tracks, pausing and resuming.
    sleep: SleepTimer,
    net: Option<NetCache>,
    ticket: Option<Ticket>,
    /// The loaded track's file set, protected while it is loaded.
    lease: Option<Lease>,
    /// What is actually loaded: `queue.current()` is not it for a track
    /// played from the user queue.
    loaded: Option<Track>,
    skip: Option<SkipRun>,
    /// Set when a ticket opens: the service must be running to resolve it.
    pub wants_service: bool,
    /// Upcoming tracks the network cache prefetches ("Precargar las siguientes").
    prefetch: usize,
}

impl Player {
    pub fn new() -> Result<Self, String> {
        let device = DeviceSinkBuilder::open_default_sink()
            .map_err(|e| format!("no audio output: {e}"))?;
        let player = RodioPlayer::connect_new(&device.mixer());
        Ok(Self {
            _device: device,
            player,
            queue: PlayQueue::new(),
            volume: 1.0,
            clock: PlayClock::new(),
            duration_ms: 0,
            appended_at: Instant::now(),
            has_source: false,
            loops: 2,
            fade_ms: 8_000,
            sleep: SleepTimer::new(),
            net: None,
            ticket: None,
            lease: None,
            loaded: None,
            skip: None,
            wants_service: false,
            prefetch: 3,
        })
    }

    pub fn set_net(&mut self, net: NetCache) {
        self.net = Some(net);
    }

    pub fn set_prefetch(&mut self, n: usize) {
        self.prefetch = n;
        self.update_window();
    }

    fn update_window(&self) {
        let Some(net) = &self.net else { return };
        // This player never adopts a new context, so prediction continues
        // with the current one past a queued track outside it.
        let (up, _) = self.queue.upcoming(self.prefetch, false);
        let paths: Vec<String> = up.into_iter().map(|t| t.path).collect();
        net.set_window(&paths);
    }

    fn drop_ticket(&mut self) {
        if let Some(t) = self.ticket.take() {
            if let (Some(id), Some(net)) = (t.id, &self.net) {
                net.drop_ticket(id);
            }
        }
    }

    /// The network gate in front of `open`.
    fn start_with(&mut self, track: &Track, autoplay: bool, start_ms: u64, dir: Dir) -> Result<(), String> {
        self.drop_ticket();
        let prepared = match &self.net {
            // "Con datos móviles: nada": only what is already on the phone plays.
            Some(n)
                if crate::net::NO_DOWNLOADS.load(std::sync::atomic::Ordering::Relaxed)
                    && n.is_mirror_path(&track.path)
                    && !matches!(
                        n.file_status(&track.path),
                        tunante_net::cache::FileStatus::Cached | tunante_net::cache::FileStatus::Pinned
                    ) =>
            {
                Prepared::Unavailable("no downloads on mobile data".into())
            }
            Some(n) => n.prepare(&track.path),
            None => Prepared::Local,
        };
        match prepared {
            Prepared::Local => self.open(track, autoplay, start_ms, None),
            Prepared::Ready(lease) => self.open(track, autoplay, start_ms, Some(lease)),
            Prepared::Pending(id) => {
                self.player.stop();
                self.has_source = false;
                self.clock.stop();
                self.duration_ms = 0;
                self.lease = None;
                self.loaded = Some(track.clone());
                self.ticket = Some(Ticket { id: Some(id), track: track.clone(), autoplay, start_ms, dir });
                self.wants_service = true;
                self.update_window();
                Ok(())
            }
            Prepared::Unavailable(_) => self.skip_unavailable(track, autoplay, start_ms, dir),
        }
    }

    fn skip_unavailable(&mut self, track: &Track, autoplay: bool, start_ms: u64, dir: Dir) -> Result<(), String> {
        if self.skip.is_none() {
            self.skip = Some(SkipRun { count: 0, snapshot: self.queue.clone(), origin: track.clone(), origin_ms: start_ms });
        }
        let limit = self.queue.tracks().len() + self.queue.get_user_queue().len() + 1;
        let run = self.skip.as_mut().expect("set");
        run.count += 1;
        let next = if run.count > limit {
            None
        } else if dir == Dir::Prev {
            self.queue.prev()
        } else {
            self.queue.next()
        };
        match next {
            Some(t) => self.start_with(&t, autoplay, 0, dir),
            None => {
                let run = self.skip.take().expect("set");
                self.player.stop();
                self.has_source = false;
                self.clock.stop();
                self.duration_ms = 0;
                self.lease = None;
                self.queue = run.snapshot;
                self.loaded = Some(run.origin.clone());
                self.ticket = Some(Ticket { id: None, track: run.origin, autoplay: false, start_ms: run.origin_ms, dir });
                Ok(())
            }
        }
    }

    /// Resolve an open ticket; true when something changed.
    fn poll_ticket(&mut self) -> bool {
        let Some(t) = &self.ticket else { return false };
        let (Some(id), Some(net)) = (t.id, &self.net) else { return false };
        match net.poll_ticket(id) {
            TicketStatus::Pending { .. } => false,
            TicketStatus::Ready(lease) => {
                let t = self.ticket.take().expect("checked");
                let _ = self.open(&t.track, t.autoplay, t.start_ms, Some(lease));
                true
            }
            TicketStatus::Failed(_) => {
                let t = self.ticket.take().expect("checked");
                let _ = self.skip_unavailable(&t.track, t.autoplay, t.start_ms, t.dir);
                true
            }
        }
    }

    pub fn loading(&self) -> bool {
        self.ticket.as_ref().map(|t| t.id.is_some()).unwrap_or(false)
    }

    /// The playlist and where we are in it, read-only — for the «Lista» panel.
    pub fn queue(&self) -> &PlayQueue {
        &self.queue
    }

    pub fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.queue.set_tracks(tracks);
    }

    pub fn play_index(&mut self, index: usize) -> Result<(), String> {
        let track = self
            .queue
            .play_index(index)
            .cloned()
            .ok_or_else(|| format!("no track at {index}"))?;
        self.start(&track, true)
    }

    /// `autoplay` false loads the track without ever unpausing.
    ///
    /// It exists for [`Player::restore`], which used to call this and then
    /// `pause()` immediately after. Microseconds apart, but the source is
    /// already appended and the mixer can pull a buffer in between — which is
    /// an audible blip on an app that promised not to make a sound on resume.
    fn start(&mut self, track: &Track, autoplay: bool) -> Result<(), String> {
        self.start_with(track, autoplay, 0, Dir::Next)
    }

    fn open(&mut self, track: &Track, autoplay: bool, start_ms: u64, lease: Option<Lease>) -> Result<(), String> {
        self.skip = None;
        // Dropping the old source kills its decoder, which is what returns the
        // console RAM. Done before spawning the next one so the two never hold
        // their emulated machines at the same time.
        self.player.stop();

        let source = PipeSource::open(
            std::path::Path::new(&track.path),
            track.duration_ms,
            self.loops,
            self.fade_ms,
        )?;

        // From the header the decoder just returned, not from the database.
        //
        // They are different numbers for anything that loops: the scan asks
        // `probe --fast`, which reports the length the file declares, while
        // `play` is told `--loops 2 --fade 8000` and produces a stream as long
        // as that makes it. Console music loops by design, so this is most of
        // the library — and taking the database's answer put the progress bar
        // and the media session's duration against the wrong total.
        self.duration_ms = source
            .total_duration()
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        self.player.append(source);
        self.player.set_volume(self.volume);
        if autoplay {
            self.player.play();
        } else {
            self.player.pause();
        }

        if autoplay {
            self.clock.start();
        } else {
            self.clock.load_paused(Duration::ZERO);
        }
        self.appended_at = Instant::now();
        self.has_source = true;
        self.lease = lease;
        self.loaded = Some(track.clone());
        if start_ms > 0 {
            let pos = Duration::from_millis(start_ms.min(self.duration_ms.max(start_ms)));
            if self.player.try_seek(pos).is_ok() {
                if autoplay {
                    self.clock.seek(pos);
                } else {
                    self.clock.load_paused(pos);
                }
            }
        }
        self.update_window();
        Ok(())
    }

    pub fn toggle_play(&mut self) {
        if let Some(t) = &mut self.ticket {
            if t.id.is_some() {
                t.autoplay = !t.autoplay;
            } else {
                let t = self.ticket.take().expect("checked");
                let _ = self.start_with(&t.track, true, t.start_ms, t.dir);
            }
            return;
        }
        if self.player.is_paused() {
            self.resume();
        } else {
            self.pause();
        }
    }

    pub fn pause(&mut self) {
        if let Some(t) = &mut self.ticket {
            t.autoplay = false;
            return;
        }
        if !self.player.is_paused() {
            self.clock.pause();
            self.player.pause();
        }
    }

    pub fn resume(&mut self) {
        if let Some(t) = &mut self.ticket {
            if t.id.is_some() {
                t.autoplay = true;
            } else {
                let t = self.ticket.take().expect("checked");
                let _ = self.start_with(&t.track, true, t.start_ms, t.dir);
            }
            return;
        }
        if self.player.is_paused() {
            self.clock.resume();
            self.player.play();
        }
    }

    pub fn is_playing(&self) -> bool {
        if let Some(t) = &self.ticket {
            return t.id.is_some() && t.autoplay;
        }
        self.has_source && !self.player.is_paused()
    }

    pub fn next(&mut self) -> bool {
        match self.queue.next() {
            Some(track) => self.start(&track, true).is_ok(),
            None => {
                self.stop();
                false
            }
        }
    }

    pub fn prev(&mut self) -> bool {
        match self.queue.prev() {
            Some(track) => self.start_with(&track, true, 0, Dir::Prev).is_ok(),
            None => false,
        }
    }

    pub fn stop(&mut self) {
        self.drop_ticket();
        self.skip = None;
        self.lease = None;
        self.loaded = None;
        self.player.stop();
        self.has_source = false;
        self.clock.stop();
        // Cleared too, or the media session keeps publishing the duration of
        // whatever was playing before.
        self.duration_ms = 0;
    }

    /// The helper does the seeking; the clock has to be told separately, or the
    /// progress bar snaps back on the next tick.
    ///
    /// Clamped, and only moved when the seek was accepted: a clock that says
    /// 4:10 of a 3:20 track is worse than one that did not move.
    pub fn seek(&mut self, ms: u64) {
        if let Some(t) = &mut self.ticket {
            t.start_ms = ms;
            return;
        }
        let pos = Duration::from_millis(ms.min(self.duration_ms.max(1)));
        if self.player.try_seek(pos).is_ok() {
            self.clock.seek(pos);
        }
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.player.set_volume(self.volume);
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.queue.set_repeat(repeat);
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.queue.set_shuffle(on);
    }

    /// Put a track next in line without disturbing what is playing.
    ///
    /// The user queue is a layer over the queue, not a replacement for it: the
    /// folder you were listening to is still there underneath when the
    /// enqueued tracks run out.
    /// How long a track that loops forever lasts.
    ///
    /// The whole repertoire this player exists for loops by design and has no
    /// ending of its own, so these two numbers *are* the duration. They take
    /// effect on the next track: the one playing was already handed its
    /// settings when its decoder was spawned.
    pub fn set_loop_settings(&mut self, loops: u32, fade_ms: u64) {
        self.loops = loops.max(1);
        self.fade_ms = fade_ms;
    }

    pub fn loops(&self) -> u32 {
        self.loops
    }

    pub fn fade_ms(&self) -> u64 {
        self.fade_ms
    }

    /// Play something that was waiting, now, and take it out of the queue.
    ///
    /// The rest of the queue keeps its order and the folder underneath is
    /// untouched: jumping to the third thing waiting should not throw away the
    /// first two.
    pub fn play_queued(&mut self, track_id: &str) -> Result<(), String> {
        let track = self
            .queue
            .get_user_queue()
            .iter()
            .find(|t| t.id == track_id)
            .cloned()
            .ok_or("that track is no longer waiting")?;
        self.queue.dequeue_track(track_id);
        self.start(&track, true)
    }

    pub fn dequeue(&mut self, track_id: &str) {
        self.queue.dequeue_track(track_id);
    }

    pub fn move_in_queue(&mut self, from: usize, to: usize) {
        self.queue.move_in_user_queue(from, to);
    }

    pub fn enqueue(&mut self, track: Track) {
        self.queue.enqueue_track(track);
        self.start_if_idle();
    }

    /// Put a batch at the end of the queue, and start it if nothing was playing.
    ///
    /// Shared by every path that adds more than one track, so a folder, a
    /// console and a game all behave the same when the player is idle.
    pub fn enqueue_many(&mut self, tracks: Vec<Track>) {
        for t in tracks {
            self.queue.enqueue_track(t);
        }
        self.start_if_idle();
    }

    /// Queueing onto a stopped player has to make a sound.
    ///
    /// Without this "Añadir a la cola" on an idle player was indistinguishable
    /// from a button that does nothing: the count went up and the phone stayed
    /// silent, with no way to start what had just been added except finding one
    /// of the tracks again in the library and tapping it. tunante's
    /// `enqueue_all` has always taken the first one in this case.
    ///
    /// A playlist is deliberately not routed through here -- see
    /// `nativeEnqueuePlaylist`. Those two buttons promise to add and nothing
    /// more.
    fn start_if_idle(&mut self) {
        if self.queue.current().is_none() {
            self.next();
        }
    }

    /// What is waiting, in order. Does not include what is playing.
    pub fn user_queue(&self) -> &[Track] {
        self.queue.get_user_queue()
    }

    /// Empty the waiting list, leaving what is playing alone.
    ///
    /// Not `clear_queue`: the context underneath — the folder you were
    /// listening to — is not what "clear the queue" means when the queue is the
    /// thing layered on top of it.
    pub fn clear_user_queue(&mut self) {
        self.queue.clear_user_queue();
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn shuffle(&self) -> bool {
        self.queue.shuffle()
    }

    pub fn repeat(&self) -> RepeatMode {
        self.queue.repeat()
    }

    /// The track the session should come back to.
    pub fn current_path(&self) -> Option<String> {
        if let Some(t) = &self.ticket {
            return Some(t.track.path.clone());
        }
        self.queue.current().map(|t| t.path.clone())
    }

    pub fn start_sleep_timer(&mut self, minutes: u64) {
        self.sleep.start(minutes);
    }

    pub fn cancel_sleep_timer(&mut self) {
        self.sleep.cancel();
    }

    /// Load a queue and land on `index` **paused**, at `position_ms`.
    ///
    /// Resuming a session must not make noise: a phone that starts playing in a
    /// pocket because it was rebooted is worse than one that forgot.
    pub fn restore(&mut self, tracks: Vec<Track>, index: usize, position_ms: u64) -> Result<(), String> {
        self.set_tracks(tracks);
        let track = self
            .queue
            .play_index(index)
            .cloned()
            .ok_or_else(|| format!("no track at {index}"))?;
        // The position travels with the start, so a remote track that is
        // still downloading (or offline) keeps it in its ticket.
        self.start_with(&track, false, position_ms, Dir::Next)
    }

    pub fn position_ms(&self) -> u64 {
        if let Some(t) = &self.ticket {
            return t.start_ms;
        }
        self.clock.position_ms()
    }

    /// Advance the queue when the current track has run out.
    ///
    /// Returns true if the track changed, so the caller knows to refresh the
    /// notification and the media session rather than doing it every tick.
    pub fn tick(&mut self) -> bool {
        // Before the early return below: a ticket has no source yet.
        if self.ticket.is_some() {
            return self.poll_ticket();
        }
        if !self.has_source || self.player.is_paused() {
            return false;
        }
        // Counted against wall-clock ticks rather than against played samples,
        // which is what the user means: "in twenty minutes", not "after twenty
        // minutes of audio".
        if self.sleep.tick(TICK_MS) {
            // Stopped, not paused, which is what tunante does. Pausing
            // would leave the decoder process alive all night holding its
            // console's RAM — killing it is how that memory comes back.
            self.stop();
            log::info!("sleep timer ran out");
            return true;
        }
        // Covers the gap between appending a source and the mixer pulling from
        // it, during which rodio reports the track as already over.
        if self.appended_at.elapsed() < Duration::from_millis(500) {
            return false;
        }
        if self.player.empty() {
            self.next();
            return true;
        }
        false
    }

    pub fn state(&self) -> serde_json::Value {
        fn card(t: &Track) -> serde_json::Value {
            serde_json::json!({
                "title": if t.title.is_empty() { t.path.rsplit('/').next().unwrap_or("").to_string() } else { t.title.clone() },
                "artist": t.artist, "album": t.album, "path": t.path,
            })
        }
        let current = self.loaded.as_ref().or_else(|| self.queue.current());
        serde_json::json!({
            "ok": true,
            "playing": self.is_playing(),
            // A ticket counts as a source: without it Compose would show
            // "No suena nada" for every download.
            "hasSource": self.has_source || self.ticket.is_some(),
            "loading": self.loading(),
            "positionMs": self.position_ms(),
            "durationMs": self.duration_ms,
            "index": self.queue.current_index(),
            "queueLen": self.queue.tracks().len(),
            "shuffle": self.queue.shuffle(),
            "repeat": self.queue.repeat() as u8,
            "volume": self.volume,
            "sleepMinutes": if self.sleep.is_running() { self.sleep.remaining_minutes() } else { 0 },
            "queued": self.queue.get_user_queue().len(),
            "loops": self.loops,
            "fadeSeconds": self.fade_ms / 1000,
            "queuedNext": self.queue.get_user_queue().first().map(|t| {
                if t.title.is_empty() { t.path.rsplit('/').next().unwrap_or("").to_string() }
                else { t.title.clone() }
            }).unwrap_or_default(),
            "title": current.map(|t| t.title.clone()).unwrap_or_default(),
            "artist": current.map(|t| t.artist.clone()).unwrap_or_default(),
            "album": current.map(|t| t.album.clone()).unwrap_or_default(),
            "path": current.map(|t| t.path.clone()).unwrap_or_default(),
            // The cards either side of the Playing carousel: exactly what ▶▶ and
            // ◀◀ would play, or null where they would stop.
            "next": self.queue.peek_next().map(card),
            "prev": self.queue.peek_prev().map(card),
        })
    }
}
