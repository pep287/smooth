//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Debug)]
pub struct Track {
    pub app: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Pixels>>,
    pub playing: bool,
    /// Seconds at the moment `at`.
    pub position: f64,
    pub duration: f64,
    pub at: Instant,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
    /// How many apps offer something to play.
    pub sources: usize,
}
impl Track {
    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}
impl PartialEq for Track {
    fn eq(&self, o: &Self) -> bool {
        let same_cover = match (&self.cover, &o.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_cover
            && (&self.app, &self.title, &self.artist, self.playing, self.duration, self.can_next, self.can_prev, self.can_seek, self.sources)
                == (&o.app, &o.title, &o.artist, o.playing, o.duration, o.can_next, o.can_prev, o.can_seek, o.sources)
            && (self.now() - o.now()).abs() < 1.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    /// Sessions came or went; look again.
    Sessions,
    /// Something about the current one changed.
    Changed,
    /// Title or cover changed.
    Song,
    /// Look at the title and the cover once more, some time after they changed.
    Again,
    Toggle,
    Next,
    Prev,
    Seek(f64),
    /// Follow the next app that has something to play.
    Other,
    Players,
    Preview(u64, Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Previous,
    Play,
    Pause,
    Next,
}

/// Window previews need only the transport state, even for players that are not current.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: u64,
    pub app: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

struct Transport {
    key: u64,
    run: Run,
    app: String,
    session: Session,
    token: i64,
}
impl Transport {
    fn new(key: u64, session: Session, tx: &Sender<Cmd>) -> Result<Self> {
        let app = session.SourceAppUserModelId()?.to_string();
        let tx = tx.clone();
        let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Cmd::Players);
            Ok(())
        }))?;
        Ok(Self { key, run: Run::default(), app, session, token })
    }

    fn state(&self) -> Result<Player> {
        let info = self.session.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    /// How long it still counts. `None` is for good.
    fn left(&self, now: Instant) -> Option<Duration> {
        if self.run.playing || !lingers(&self.app) {
            return None;
        }
        let ago = self.session.GetTimelineProperties().ok().and_then(|t| said(&t));
        Some(left(&self.run, ago.map_or(FORGET, Duration::from_secs_f64), now))
    }

    fn press(&self, button: Button) -> Result<()> {
        let s = &self.session;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        match button {
            Button::Previous if c.IsPreviousEnabled()? => {
                s.TrySkipPreviousAsync()?;
            }
            Button::Next if c.IsNextEnabled()? => {
                s.TrySkipNextAsync()?;
            }
            Button::Pause if playing && c.IsPauseEnabled()? => {
                s.TryPauseAsync()?;
            }
            Button::Play if !playing && c.IsPlayEnabled()? => {
                s.TryPlayAsync()?;
            }
            Button::Play | Button::Pause if playing == (button == Button::Pause) && c.IsPlayPauseToggleEnabled()? => {
                s.TryTogglePlayPauseAsync()?;
            }
            _ => {}
        }
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.token);
    }
}

/// Windows also announces new sessions when only the current one changed. The same session keeps its key, its events and
/// what is known about it. Another one of the same app gets a new key, so a stale click cannot reach it.
fn refresh<S: PartialEq, T>(known: &mut Vec<T>, sessions: &[S], session: impl Fn(&T) -> &S, mut connect: impl FnMut(&S) -> Option<T>) {
    let mut before = std::mem::take(known);
    *known = sessions
        .iter()
        .filter_map(|s| match before.iter().position(|t| session(t) == s) {
            Some(i) => Some(before.swap_remove(i)),
            None => connect(s),
        })
        .collect();
}

/// Between two songs a player stops for a moment. That is no new start.
const BREATH: Duration = Duration::from_secs(3);

/// Since when a player plays.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Run {
    playing: bool,
    started: Option<Instant>,
    stopped: Option<Instant>,
}
impl Run {
    /// Whether it has just started.
    fn step(&mut self, playing: bool, now: Instant) -> bool {
        if playing == self.playing {
            return false;
        }
        self.playing = playing;
        if !playing {
            self.stopped = Some(now);
            return false;
        }
        let fresh = self.stopped.is_none_or(|t| now.duration_since(t) > BREATH);
        if fresh {
            self.started = Some(now);
        }
        fresh
    }
}

/// Which player to show: the one somebody picked, else the one that started last of those that play. When nothing plays
/// it stays with the one shown, and only then asks Windows, whose current player is often one that was paused long ago.
fn choose(all: &[(u64, Run)], picked: Option<u64>, shown: Option<u64>, windows: Option<u64>) -> Option<u64> {
    let there = |k: &u64| all.iter().any(|(a, _)| a == k);
    let playing = all.iter().filter(|(_, r)| r.playing).max_by_key(|(k, r)| (r.started, Some(*k) == shown, Some(*k) == windows)).map(|(k, _)| *k);
    picked.filter(there).or(playing).or(shown.filter(there)).or(windows.filter(there)).or(all.first().map(|(k, _)| *k))
}

/// How long a video may be paused before it counts as left behind.
const FORGET: Duration = Duration::from_secs(60);

/// Firefox and its relatives, such as Zen, keep telling Windows about a video for hours after it was paused, and would
/// hide every other player that is paused. Their name is a number made from the folder they are in.
fn lingers(app: &str) -> bool {
    (app.len() == 16 && app.bytes().all(|b| b.is_ascii_hexdigit())) || app.starts_with("Mozilla.Firefox")
}

/// How long a paused video still counts. `said` is how long ago its player last said where it is.
fn left(run: &Run, said: Duration, now: Instant) -> Duration {
    let stopped = run.stopped.map_or(said, |t| now.duration_since(t));
    FORGET.saturating_sub(said.min(stopped))
}

/// How long after a change to look at the song again. Browsers announce a new title before it can be read, and the
/// picture comes later still, not always with an announcement.
const LATER: [Duration; 3] = [Duration::from_millis(300), Duration::from_millis(1200), Duration::from_millis(4000)];

fn later() -> Vec<Instant> {
    LATER.iter().rev().map(|d| Instant::now() + *d).collect()
}

/// The result of something Windows does in the background. A player that hangs must not stop us from seeing the others.
macro_rules! within {
    ($op:expr, $ms:expr) => {
        $op.and_then(|op| {
            let until = Instant::now() + Duration::from_millis($ms);
            // 0 is `AsyncStatus::Started`.
            while op.Status()?.0 == 0 {
                if Instant::now() > until {
                    let _ = op.Cancel();
                    return Err(Error::from(windows::Win32::Foundation::E_ABORT));
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            op.GetResults()
        })
    };
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference) -> Option<Pixels> {
    let s = within!(r.OpenReadAsync(), 800).ok()?;
    let n = s.Size().ok()?;
    if n == 0 || n > 20_000_000 {
        return None;
    }
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    within!(rd.LoadAsync(n as u32), 800).ok()?;
    let mut b = vec![0u8; n as usize];
    rd.ReadBytes(&mut b).ok()?;
    image::decode(&b, 400).ok()
}

struct Watch {
    session: Session,
    tokens: [i64; 3],
}
impl Watch {
    fn new(session: Session, tx: &Sender<Cmd>) -> Result<Watch> {
        let send = |c: Cmd| {
            let tx = tx.clone();
            move || {
                let _ = tx.send(c);
                Ok(())
            }
        };
        let (a, b, c) = (send(Cmd::Song), send(Cmd::Changed), send(Cmd::Changed));
        let tokens = [
            session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| a()))?,
            session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| b()))?,
            session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| c()))?,
        ];
        Ok(Watch { session, tokens })
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.tokens[0]);
        let _ = self.session.RemovePlaybackInfoChanged(self.tokens[1]);
        let _ = self.session.RemoveTimelinePropertiesChanged(self.tokens[2]);
    }
}

/// How long ago a player last said where it is. Some never do.
fn said(t: &GlobalSystemMediaTransportControlsSessionTimelineProperties) -> Option<f64> {
    let stamp = t.LastUpdatedTime().ok()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    (stamp > 1e9).then(|| (now - stamp).max(0.0))
}

fn read(s: &Session, song: &(String, String, Option<Arc<Pixels>>), sources: usize) -> Result<Track> {
    let i = s.GetPlaybackInfo()?;
    let c = i.Controls()?;
    let t = s.GetTimelineProperties()?;
    let playing = i.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
    let end = t.EndTime()?.Duration as f64 / TICKS - t.StartTime()?.Duration as f64 / TICKS;
    // The position is as old as its timestamp says.
    let age = said(&t).filter(|_| playing).map_or(0.0, |a| a.min(6.0 * 3600.0));
    Ok(Track {
        app: s.SourceAppUserModelId()?.to_string(),
        title: song.0.clone(),
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position: (t.Position()?.Duration as f64 / TICKS + age).max(0.0),
        duration: end.max(0.0),
        at: Instant::now(),
        can_next: c.IsNextEnabled()?,
        can_prev: c.IsPreviousEnabled()?,
        can_seek: c.IsPlaybackPositionEnabled()? && end > 0.0,
        sources,
    })
}

pub fn start(post: Post<Option<Track>>, post_players: Post<Vec<Player>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let own = tx.clone();
    crate::util::thread("media", move || {
        let Ok(m) = Manager::RequestAsync().and_then(|a| a.join()) else { return };
        let send = own.clone();
        let _ = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let send = own.clone();
        let _ = m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let mut watch: Option<Watch> = None;
        let mut picked: Option<u64> = None;
        let mut shown: Option<u64> = None;
        let mut again: Vec<Instant> = vec![];
        let mut song = (String::new(), String::new(), None);
        let mut last: Option<Track> = None;
        let mut cmd = Cmd::Sessions;
        let mut transports = Vec::<Transport>::new();
        let mut players = Vec::new();
        let mut sequence = 0;
        loop {
            if cmd == Cmd::Sessions {
                let all: Vec<Session> = m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                refresh(
                    &mut transports,
                    &all,
                    |t| &t.session,
                    |s| {
                        sequence += 1;
                        Transport::new(sequence, s.clone(), &own).ok()
                    },
                );
            }
            if let Cmd::Preview(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.press(button);
                }
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Players) {
                let next: Vec<_> = transports.iter().filter_map(|p| p.state().ok()).collect();
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
            }
            // Whoever starts to play is what somebody wants to see, also after they picked another one.
            let time = Instant::now();
            for t in &mut transports {
                let on = players.iter().any(|p| p.key == t.key && p.playing);
                if !t.run.step(on, time) {
                    continue;
                }
                if picked.is_some_and(|k| k != t.key) {
                    picked = None;
                }
                if shown == Some(t.key) {
                    again = later();
                }
            }
            let mut forget: Option<Duration> = None;
            let mut runs = vec![];
            for t in &transports {
                match t.left(time) {
                    Some(Duration::ZERO) => continue,
                    Some(d) => forget = Some(forget.map_or(d, |f| f.min(d))),
                    None => {}
                }
                runs.push((t.key, t.run));
            }
            let forget = forget.map(|d| time + d);
            if cmd == Cmd::Other && runs.len() > 1 {
                let at = runs.iter().position(|(k, _)| Some(*k) == shown).unwrap_or(0);
                picked = Some(runs[(at + 1) % runs.len()].0);
            }
            let gone = shown.is_some_and(|s| runs.iter().all(|(k, _)| *k != s));
            if matches!(cmd, Cmd::Sessions | Cmd::Players | Cmd::Other) || watch.is_none() || gone {
                // It comes as an object of its own, not equal to the one in the list.
                let current = m.GetCurrentSession().and_then(|c| c.SourceAppUserModelId()).ok().map(|n| n.to_string());
                let current = transports.iter().find(|t| Some(&t.app) == current.as_ref()).map(|t| t.key);
                let chosen = choose(&runs, picked, shown, current);
                if chosen != shown || watch.is_none() {
                    watch = transports.iter().find(|t| Some(t.key) == chosen).and_then(|t| Watch::new(t.session.clone(), &own).ok());
                    shown = chosen;
                    // Never the title of one player on another.
                    song = Default::default();
                    cmd = Cmd::Song;
                }
            }
            if cmd == Cmd::Song {
                again = later();
            }
            if let Some(w) = &watch {
                let s = &w.session;
                let _ = match cmd {
                    Cmd::Toggle => s.TryTogglePlayPauseAsync().map(|_| ()),
                    Cmd::Next => s.TrySkipNextAsync().map(|_| ()),
                    Cmd::Prev => s.TrySkipPreviousAsync().map(|_| ()),
                    Cmd::Seek(t) => s.TryChangePlaybackPositionAsync((t * TICKS) as i64).map(|_| ()),
                    _ => Ok(()),
                };
                if matches!(cmd, Cmd::Song | Cmd::Again) {
                    if let Ok(p) = within!(s.TryGetMediaPropertiesAsync(), 1500) {
                        let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                        let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                        let new = p.Thumbnail().ok().and_then(|t| cover(&t));
                        // Keep the same picture object when nothing changed, so nothing is redrawn.
                        let keep = song.0 == title && song.1 == artist && song.2.as_deref() == new.as_ref();
                        if !keep {
                            song = (title, artist, new.map(Arc::new));
                        }
                    }
                }
            } else {
                song = Default::default();
                again.clear();
            }
            let now = watch.as_ref().and_then(|w| read(&w.session, &song, runs.len()).ok()).filter(|t| !t.title.is_empty());
            // Another length means another song, even if nobody said so.
            if let (Some(n), Some(l), true) = (&now, &last, again.is_empty()) {
                if n.app == l.app && n.title == l.title && (n.duration - l.duration).abs() > 1.0 {
                    again = later();
                }
            }
            if now != last {
                last = now.clone();
                post(now);
            }
            let next = match again.last().copied().into_iter().chain(forget).min() {
                Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            cmd = match next {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) if again.last().is_some_and(|t| *t <= Instant::now()) => {
                    again.pop();
                    Cmd::Again
                }
                // A paused video has been left behind.
                Err(RecvTimeoutError::Timeout) => Cmd::Players,
                Err(_) => break,
            };
            // Players announce every change several times over.
            while cmd == Cmd::Changed {
                match rx.try_recv() {
                    Ok(c) => cmd = c,
                    Err(_) => break,
                }
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(started: Option<Instant>) -> Run {
        Run { playing: started.is_some(), started, stopped: None }
    }

    #[test]
    fn follows_whoever_started_last() {
        let t = Instant::now();
        let (spotify, zen) = (1, 2);
        let later = t + Duration::from_secs(9);
        // Windows still calls Spotify the current one.
        assert_eq!(choose(&[(spotify, run(None)), (zen, run(Some(t)))], None, Some(spotify), Some(spotify)), Some(zen));
        assert_eq!(choose(&[(spotify, run(Some(t))), (zen, run(Some(later)))], None, Some(spotify), Some(spotify)), Some(zen));
        // All paused: stay.
        assert_eq!(choose(&[(spotify, run(None)), (zen, run(None))], None, Some(zen), Some(spotify)), Some(zen));
        // Picked by hand, and gone again.
        assert_eq!(choose(&[(spotify, run(None)), (zen, run(Some(t)))], Some(spotify), Some(zen), Some(zen)), Some(spotify));
        assert_eq!(choose(&[(zen, run(None))], Some(spotify), Some(spotify), None), Some(zen));
        assert_eq!(choose(&[], None, Some(zen), None), None);
    }

    #[test]
    fn a_gap_between_songs_is_no_new_start() {
        let t = Instant::now();
        let s = |n| t + Duration::from_secs(n);
        let mut r = Run::default();
        assert!(r.step(true, s(0)) && !r.step(true, s(1)));
        assert!(!r.step(false, s(100)) && !r.step(true, s(101)));
        assert_eq!(r.started, Some(s(0)));
        assert!(!r.step(false, s(200)) && r.step(true, s(210)));
        assert_eq!(r.started, Some(s(210)));
    }

    #[test]
    fn a_video_left_behind_is_forgotten() {
        assert!(lingers("F0DC299D809B9700") && lingers("308046B0AF4A39CB"));
        assert!(!lingers("Spotify.exe") && !lingers("MSEdge") && !lingers("Chrome"));
        let t = Instant::now();
        let s = Duration::from_secs;
        // Paused long before we came.
        assert_eq!(left(&run(None), s(1700), t), s(0));
        assert_eq!(left(&run(None), s(10), t), s(50));
        // It played on for long without saying where it is, and has just stopped.
        let stopped = Run { stopped: Some(t), ..run(None) };
        assert_eq!(left(&stopped, s(600), t), s(60));
        assert_eq!(left(&stopped, s(600), t + s(25)), s(35));
        assert_eq!(left(&stopped, s(660), t + s(60)), s(0));
        // Somebody moved to another place in it while it was paused.
        assert_eq!(left(&stopped, s(5), t + s(600)), s(55));
    }

    #[test]
    fn the_same_session_keeps_its_key() {
        // A session is an app and which of its copies.
        let mut n = 0;
        let mut known: Vec<((&str, u32), u32)> = vec![];
        let mut see = |known: &mut Vec<_>, all: &[(&'static str, u32)]| {
            refresh(known, all, |t: &((&'static str, u32), u32)| &t.0, |s| {
                n += 1;
                Some((*s, n))
            })
        };
        see(&mut known, &[("spotify", 1), ("zen", 1)]);
        see(&mut known, &[("zen", 1), ("spotify", 1)]);
        assert_eq!(known, [(("zen", 1), 2), (("spotify", 1), 1)]);
        see(&mut known, &[("spotify", 2), ("zen", 1)]);
        assert_eq!(known, [(("spotify", 2), 3), (("zen", 1), 2)]);
    }
}
