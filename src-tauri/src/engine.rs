use crossbeam_channel::{RecvTimeoutError, Sender};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use valser_core::audio::{Audio, PlaybackState};
use valser_core::equalizer::{BANDS, EqConfig, EqSettings};
use valser_core::playlist::{FilterScope, Playlist, Track, collect_audio_files};
use valser_core::store::{AppState, Settings, Store, TrackRecord};

const TICK: Duration = Duration::from_secs(1);
/// The output is closed after being paused this long, so the audio device can sleep.
const RELEASE_AFTER: Duration = Duration::from_secs(30);
const SAVE_POSITION_EVERY: Duration = Duration::from_secs(5);
const LOAD_CHUNK: usize = 100;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Cmd {
    Ready,
    Play {
        index: usize,
    },
    Toggle,
    Pause,
    Resume,
    Stop,
    Next,
    Prev,
    Seek {
        secs: f64,
    },
    SeekBy {
        secs: f64,
    },
    Volume {
        value: f32,
    },
    Remove {
        index: usize,
    },
    Clear,
    Shuffle,
    Filter {
        text: String,
        scope: FilterScope,
    },
    Genre {
        name: String,
        blacklist: bool,
    },
    ClearGenres,
    Add {
        paths: Vec<PathBuf>,
    },
    Equalizer {
        config: EqConfig,
    },
    #[serde(skip)]
    Queued(usize),
    #[serde(skip)]
    Loaded(Vec<TrackRecord>),
    #[serde(skip)]
    DeviceLost(u64),
    #[serde(skip)]
    Ended(u64),
}

/// Playback info shared with the system media controls.
pub struct MediaState {
    pub state: PlaybackState,
    pub title: String,
    pub artist: String,
    pub length: f64,
    pub position: f64,
}

#[derive(Serialize)]
struct Row<'a> {
    index: usize,
    name: &'a str,
    duration: Option<f64>,
}

#[derive(Serialize)]
struct Genre {
    name: String,
    count: usize,
    mode: &'static str,
}

#[derive(Serialize)]
struct PlaylistView<'a> {
    rows: Vec<Row<'a>>,
    total: usize,
    genres: Vec<Genre>,
    filter: &'a str,
    scope: FilterScope,
}

#[derive(Serialize)]
struct EqualizerView {
    bands: [f32; 16],
    config: EqConfig,
}

#[derive(Serialize)]
struct Status<'a> {
    state: PlaybackState,
    position: f64,
    duration: Option<f64>,
    volume: f32,
    current: Option<usize>,
    title: Option<&'a str>,
    has_prev: bool,
    has_next: bool,
    loaded: usize,
    queued: usize,
}

struct Engine {
    app: AppHandle,
    tx: Sender<Cmd>,
    store: Store,
    settings: Settings,
    eq: Arc<EqSettings>,
    audio: Option<Audio>,
    /// Bumped on each output reopen, so errors from an old output are ignored.
    output: u64,
    /// Bumped on each play, so end events from an old track are ignored.
    track: u64,
    playlist: Playlist,
    state: PlaybackState,
    duration: Option<Duration>,
    volume: f32,
    queued: usize,
    loaded: usize,
    resume: Option<(u64, f64)>,
    last_save: Instant,
    next_tick: Instant,
    paused_since: Instant,
    #[cfg(target_os = "linux")]
    mpris: smol::channel::Sender<MediaState>,
}

pub fn spawn(app: AppHandle, store: Store) -> Sender<Cmd> {
    let (tx, rx) = crossbeam_channel::unbounded();
    #[cfg(target_os = "linux")]
    let mpris = crate::mpris::spawn(tx.clone());
    #[cfg(target_os = "android")]
    crate::android::listen(tx.clone());
    let engine_tx = tx.clone();

    std::thread::spawn(move || {
        let mut engine = Engine {
            app,
            tx: engine_tx,
            settings: store.load_settings(),
            store,
            eq: Arc::default(),
            audio: None,
            output: 0,
            track: 0,
            playlist: Playlist::default(),
            state: PlaybackState::Stopped,
            duration: None,
            volume: 1.0,
            queued: 0,
            loaded: 0,
            resume: None,
            last_save: Instant::now(),
            next_tick: Instant::now(),
            paused_since: Instant::now(),
            #[cfg(target_os = "linux")]
            mpris,
        };
        engine.eq.set(&engine.settings.equalizer);
        engine.restore();
        loop {
            let cmd = match engine.wake_at() {
                Some(deadline) => rx.recv_deadline(deadline),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match cmd {
                Ok(cmd) => engine.handle(cmd),
                Err(RecvTimeoutError::Timeout) => engine.tick(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    tx
}

impl Engine {
    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Ready => {
                self.emit_playlist();
                let view = EqualizerView {
                    bands: BANDS,
                    config: self.settings.equalizer,
                };
                let _ = self.app.emit("equalizer", &view);
                self.emit_media();
            }
            Cmd::Play { index } => self.play(index),
            Cmd::Toggle => self.toggle(),
            Cmd::Pause if self.state == PlaybackState::Playing => self.toggle(),
            Cmd::Resume if self.state != PlaybackState::Playing => self.toggle(),
            Cmd::Pause | Cmd::Resume => {}
            Cmd::Stop => self.stop(),
            Cmd::Next => self
                .playlist
                .next_track()
                .into_iter()
                .for_each(|i| self.play(i)),
            Cmd::Prev => self
                .playlist
                .prev_track()
                .into_iter()
                .for_each(|i| self.play(i)),
            Cmd::Seek { secs } => self.seek(secs),
            Cmd::SeekBy { secs } => self.seek(self.position() + secs),
            Cmd::Volume { value } => {
                self.volume = value;
                if let Some(audio) = &mut self.audio {
                    audio.set_volume(value);
                }
            }
            Cmd::Remove { index } => {
                let Some(track) = self.playlist.tracks.get(index) else {
                    return;
                };
                let _ = self.store.remove_track(track.id);
                let was_current = self.playlist.current == Some(index);
                self.playlist.remove_track(index);
                if was_current {
                    self.stop();
                }
                self.changed();
            }
            Cmd::Clear => {
                let _ = self.store.clear_all_tracks();
                self.playlist.tracks.clear();
                self.playlist.current = None;
                self.stop();
                self.changed();
            }
            Cmd::Shuffle => {
                self.playlist.shuffle();
                self.changed();
            }
            Cmd::Filter { text, scope } => {
                self.playlist.filter = text;
                self.playlist.scope = scope;
                self.changed();
            }
            Cmd::Genre {
                name,
                blacklist: true,
            } => {
                self.playlist.toggle_blacklist(&name);
                self.changed();
            }
            Cmd::Genre {
                name,
                blacklist: false,
            } => {
                self.playlist.toggle_whitelist(&name);
                self.changed();
            }
            Cmd::ClearGenres => {
                self.playlist.genre_whitelist.clear();
                self.playlist.genre_blacklist.clear();
                self.changed();
            }
            Cmd::Add { paths } => self.load(paths),
            Cmd::Equalizer { config } => {
                self.eq.set(&config);
                self.settings.equalizer = config;
                if let Err(e) = self.store.save_settings(&self.settings) {
                    eprintln!("Failed to save settings: {e}");
                }
            }
            Cmd::Queued(count) => {
                if self.loaded == self.queued {
                    self.loaded = 0;
                    self.queued = 0;
                }
                self.queued += count;
            }
            Cmd::Loaded(records) => self.insert(records),
            Cmd::DeviceLost(output) if output == self.output => self.reopen_output(),
            Cmd::DeviceLost(_) => {}
            Cmd::Ended(track) if track == self.track => match self.playlist.next_track() {
                Some(next) => self.play(next),
                None => self.stop(),
            },
            Cmd::Ended(_) => {}
        }
        self.emit_status();
    }

    /// When the thread has something to do without a command, `None` sleeps until the next one.
    fn wake_at(&self) -> Option<Instant> {
        match self.state {
            PlaybackState::Playing => Some(self.next_tick),
            PlaybackState::Paused if self.audio.is_some() => Some(self.paused_since + RELEASE_AFTER),
            _ => None,
        }
    }

    fn tick(&mut self) {
        match self.state {
            PlaybackState::Playing => {
                self.next_tick = Instant::now() + TICK;
                if self.last_save.elapsed() >= SAVE_POSITION_EVERY {
                    self.save_position();
                }
                self.emit_status();
            }
            PlaybackState::Paused => self.release(),
            PlaybackState::Stopped => {}
        }
    }

    /// Closes the output, playing again reopens it at the same position.
    fn release(&mut self) {
        if let (Some(track), Some(audio)) = (self.current_track(), &self.audio) {
            self.resume = Some((track.id, audio.position().as_secs_f64()));
        }
        self.audio = None;
    }

    fn open_output(&mut self) {
        self.audio = None;
        self.output += 1;
        let (tx, output) = (self.tx.clone(), self.output);
        self.audio = Audio::new(self.eq.clone(), move || {
            let _ = tx.send(Cmd::DeviceLost(output));
        });
        match &mut self.audio {
            Some(audio) => audio.set_volume(self.volume),
            None => eprintln!("Failed to open audio output device"),
        }
    }

    /// Opens the new default output and continues the current track where it was.
    fn reopen_output(&mut self) {
        self.release();
        if self.state == PlaybackState::Playing
            && let Some(index) = self.playlist.current
        {
            self.play(index);
        }
    }

    fn play(&mut self, index: usize) {
        if self.audio.is_none() {
            self.open_output();
        }
        let Some(track) = self.playlist.tracks.get(index) else {
            return;
        };
        let Some(audio) = &mut self.audio else { return };
        self.playlist.current = Some(index);
        self.track += 1;
        let (tx, id) = (self.tx.clone(), self.track);
        self.duration = audio.play(&track.path, move || {
            let _ = tx.send(Cmd::Ended(id));
        });
        if let Some((id, secs)) = self.resume.take()
            && id == track.id
        {
            audio.seek(Duration::from_secs_f64(secs));
        }
        self.state = PlaybackState::Playing;
        self.next_tick = Instant::now() + TICK;
        self.save_state();
        self.emit_media();
    }

    fn toggle(&mut self) {
        match (self.state, &mut self.audio) {
            (PlaybackState::Playing, Some(audio)) => {
                audio.toggle_pause();
                self.state = PlaybackState::Paused;
                self.paused_since = Instant::now();
                self.save_position();
            }
            (PlaybackState::Paused, Some(audio)) => {
                audio.toggle_pause();
                self.state = PlaybackState::Playing;
                self.next_tick = Instant::now() + TICK;
            }
            // Stopped, or paused with the output released
            _ => {
                if let Some(index) = self.playlist.current.or_else(|| self.playlist.next_track()) {
                    self.play(index);
                }
            }
        }
        self.emit_media();
    }

    fn stop(&mut self) {
        self.audio = None;
        self.resume = None;
        self.state = PlaybackState::Stopped;
        self.duration = None;
        self.emit_media();
    }

    fn seek(&mut self, secs: f64) {
        let secs = secs.max(0.0);
        if let Some(audio) = &mut self.audio {
            audio.seek(Duration::from_secs_f64(secs));
        } else if let (PlaybackState::Paused, Some(track)) = (self.state, self.current_track()) {
            self.resume = Some((track.id, secs));
        }
        self.emit_media();
    }

    fn position(&self) -> f64 {
        match (self.state, &self.audio, self.resume) {
            (PlaybackState::Stopped, ..) => 0.0,
            (_, Some(audio), _) => audio.position().as_secs_f64(),
            (_, None, Some((_, secs))) => secs,
            (_, None, None) => 0.0,
        }
    }

    /// Tags are read on a separate thread, results come back as commands.
    fn load(&self, paths: Vec<PathBuf>) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let files = collect_audio_files(paths);
            let _ = tx.send(Cmd::Queued(files.len()));
            for chunk in files.chunks(LOAD_CHUNK) {
                let records = chunk
                    .iter()
                    .map(|p| Track::new(p.clone()).to_record())
                    .collect();
                let _ = tx.send(Cmd::Loaded(records));
            }
        });
    }

    fn insert(&mut self, records: Vec<TrackRecord>) {
        self.loaded += records.len();
        match self.store.insert_tracks_batch(&records) {
            Ok(ids) => {
                for (record, id) in records
                    .into_iter()
                    .zip(ids)
                    .filter_map(|(r, id)| Some((r, id?)))
                {
                    if !self.playlist.tracks.iter().any(|t| t.id == id) {
                        let mut track = Track::from_record(record);
                        track.id = id;
                        self.playlist.tracks.push(track);
                    }
                }
            }
            Err(e) => eprintln!("Batch insert failed: {e}"),
        }
        if self.playlist.current.is_none() && !self.playlist.tracks.is_empty() {
            self.playlist.current = Some(0);
        }
        if self.loaded >= self.queued {
            self.changed();
        }
    }

    fn restore(&mut self) {
        let state = self.store.load_state();
        let records = if state.playlist_order.is_empty() {
            self.store.load_all_tracks()
        } else {
            self.store.load_tracks_by_ids(&state.playlist_order)
        };
        self.playlist.tracks = records
            .unwrap_or_default()
            .into_iter()
            .map(Track::from_record)
            .collect();
        self.playlist.genre_whitelist = state.genre_whitelist.into_iter().collect();
        self.playlist.genre_blacklist = state.genre_blacklist.into_iter().collect();
        self.playlist.current = state
            .current_index
            .filter(|&i| i < self.playlist.tracks.len());
        self.playlist.filter = state.filter_text;
        self.playlist.scope = state.filter_scope;

        if let Some((id, secs)) = self.store.load_position()
            && let Some(index) = self.playlist.tracks.iter().position(|t| t.id == id)
        {
            self.playlist.current = Some(index);
            self.resume = Some((id, secs));
        }
    }

    fn changed(&mut self) {
        self.save_state();
        self.emit_playlist();
    }

    fn save_state(&self) {
        let state = AppState {
            playlist_order: self.playlist.tracks.iter().map(|t| t.id).collect(),
            current_index: self.playlist.current,
            filter_text: self.playlist.filter.clone(),
            filter_scope: self.playlist.scope,
            genre_whitelist: self.playlist.genre_whitelist.iter().cloned().collect(),
            genre_blacklist: self.playlist.genre_blacklist.iter().cloned().collect(),
        };
        if let Err(e) = self.store.save_state(&state) {
            eprintln!("Failed to save state: {e}");
        }
    }

    fn save_position(&mut self) {
        self.last_save = Instant::now();
        if let Some(track) = self.current_track() {
            let _ = self.store.save_position(track.id, self.position());
        }
    }

    fn current_track(&self) -> Option<&Track> {
        self.playlist
            .current
            .and_then(|i| self.playlist.tracks.get(i))
    }

    fn emit_playlist(&self) {
        let playlist = &self.playlist;
        let rows = playlist
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| playlist.is_visible(t))
            .map(|(index, t)| Row {
                index,
                name: t.display_name(),
                duration: t.duration.map(|d| d.as_secs_f64()),
            })
            .collect();
        let genres = playlist
            .genre_counts()
            .into_iter()
            .map(|(name, count)| Genre {
                mode: if playlist.genre_whitelist.contains(&name) {
                    "whitelist"
                } else if playlist.genre_blacklist.contains(&name) {
                    "blacklist"
                } else {
                    ""
                },
                name,
                count,
            })
            .collect();
        let view = PlaylistView {
            rows,
            total: playlist.tracks.len(),
            genres,
            filter: &self.playlist.filter,
            scope: self.playlist.scope,
        };
        let _ = self.app.emit("playlist", &view);
    }

    fn emit_status(&self) {
        let track = self.current_track();
        let status = Status {
            state: self.state,
            position: self.position(),
            duration: self.duration.map(|d| d.as_secs_f64()),
            volume: self.volume,
            current: self.playlist.current,
            title: track.map(|t| match t.title.as_ref() {
                Some(title) => title.as_str(),
                None => t.display_name(),
            }),
            has_prev: self.playlist.prev_track().is_some(),
            has_next: self.playlist.next_track().is_some(),
            loaded: self.loaded,
            queued: self.queued,
        };
        let _ = self.app.emit("status", &status);
    }

    /// Only sent on changes, the system media controls advance the position by themselves.
    #[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(unused))]
    fn emit_media(&self) {
        let track = self.current_track();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let media = MediaState {
            state: self.state,
            title: track
                .map(|t| t.title.as_deref().unwrap_or(t.display_name()))
                .unwrap_or_default()
                .to_string(),
            artist: track.and_then(|t| t.artist.clone()).unwrap_or_default(),
            length: self.duration.map_or(0.0, |d| d.as_secs_f64()),
            position: self.position(),
        };
        #[cfg(target_os = "android")]
        crate::android::update(&media);
        #[cfg(target_os = "linux")]
        let _ = self.mpris.try_send(media);
    }
}
