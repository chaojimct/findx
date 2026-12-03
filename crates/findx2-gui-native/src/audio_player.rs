//! 窗内音频。MediaPlayer 只生活在专用线程上：界面线程里同步调 WinRT / Shell
//! 曾经让外壳异常直接把进程打掉。

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::{HSTRING, IInspectable, Interface};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{
    IMediaPlaybackSource, MediaPlaybackSession, MediaPlaybackState, MediaPlayer,
    MediaPlayerAudioCategory, MediaPlayerAudioDeviceType, MediaPlayerFailedEventArgs,
};
use windows::Storage::StorageFile;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};

#[derive(Clone, Debug)]
pub struct AudioStatus {
    pub playing: bool,
    pub ready: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub error: Option<String>,
    stopped: bool,
}

impl Default for AudioStatus {
    fn default() -> Self {
        Self {
            playing: false,
            ready: false,
            position_ms: 0,
            duration_ms: 0,
            error: None,
            stopped: false,
        }
    }
}

enum Cmd {
    Toggle,
    Seek(f64),
    Stop,
}

pub struct AudioHandle {
    path: String,
    tx: Sender<Cmd>,
    status: Arc<Mutex<AudioStatus>>,
}

impl AudioHandle {
    pub fn start(path: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(AudioStatus::default()));
        let worker_status = status.clone();
        let worker_path = path.clone();
        if std::thread::Builder::new()
            .name("findx-audio".into())
            .spawn(move || worker(worker_path, rx, worker_status))
            .is_err()
        {
            if let Ok(mut st) = status.lock() {
                st.error = Some("无法创建播放线程".into());
                st.ready = true;
                st.stopped = true;
            }
        }
        Self { path, tx, status }
    }

    pub fn same_file(&self, path: &str) -> bool {
        self.path == path
    }

    pub fn is_usable(&self) -> bool {
        self.status
            .lock()
            .ok()
            .is_some_and(|st| st.error.is_none() && !st.stopped)
    }

    pub fn snapshot(&self) -> AudioStatus {
        self.status.lock().map(|st| st.clone()).unwrap_or_default()
    }

    pub fn toggle(&self) {
        let _ = self.tx.send(Cmd::Toggle);
    }

    pub fn seek(&self, ratio: f64) {
        let _ = self.tx.send(Cmd::Seek(ratio.clamp(0.0, 1.0)));
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Stop);
    }
}

struct ComInit(bool);

impl ComInit {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok() && hr.0 == 0)
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn worker(path: String, rx: Receiver<Cmd>, status: Arc<Mutex<AudioStatus>>) {
    let _com = ComInit::new();
    let player = match MediaPlayer::new() {
        Ok(player) => player,
        Err(err) => {
            fail(&status, err);
            return;
        }
    };
    let failed = status.clone();
    let _ = player.MediaFailed(&TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_sender, args| {
        let mut message = "无法播放此音频".to_string();
        if let Ok(args) = args.ok() {
            if let Ok(text) = args.ErrorMessage() {
                let text = text.to_string_lossy();
                if !text.trim().is_empty() {
                    message = text;
                }
            }
        }
        fail(&failed, message);
        Ok(())
    }));
    let ended = status.clone();
    let _ = player.MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(move |_, _| {
        if let Ok(mut st) = ended.lock() {
            st.playing = false;
            st.ready = true;
            if st.duration_ms > 0 {
                st.position_ms = st.duration_ms;
            }
        }
        Ok(())
    }));
    let _ = player.SetAutoPlay(false);
    let _ = player.SetAudioCategory(MediaPlayerAudioCategory::Media);
    let _ = player.SetAudioDeviceType(MediaPlayerAudioDeviceType::Multimedia);

    let path = path.strip_prefix(r"\\?\").unwrap_or(path.as_str());
    let file = match StorageFile::GetFileFromPathAsync(&HSTRING::from(path)).and_then(|op| op.get()) {
        Ok(file) => file,
        Err(err) => {
            fail(&status, err);
            let _ = player.Close();
            mark_stopped(&status);
            return;
        }
    };
    let source = match MediaSource::CreateFromStorageFile(&file) {
        Ok(source) => source,
        Err(err) => {
            fail(&status, err);
            let _ = player.Close();
            mark_stopped(&status);
            return;
        }
    };
    let playback = match source.cast::<IMediaPlaybackSource>() {
        Ok(playback) => playback,
        Err(err) => {
            fail(&status, err);
            let _ = source.Close();
            let _ = player.Close();
            mark_stopped(&status);
            return;
        }
    };
    let mut queued = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => {
                let _ = source.Close();
                let _ = player.Close();
                mark_stopped(&status);
                return;
            }
            Ok(cmd) => queued.push(cmd),
            Err(TryRecvError::Empty) => break,
        }
    }
    if let Err(err) = player.SetSource(&playback).and_then(|_| player.Play()) {
        fail(&status, err);
        let _ = source.Close();
        let _ = player.Close();
        mark_stopped(&status);
        return;
    }
    // file / source / playback 保持到函数结束，避免播放中途释放源。

    let mut pending_seek = None;
    let mut queued = queued.into_iter();
    loop {
        let incoming = match queued.next() {
            Some(cmd) => Ok(cmd),
            None => rx.recv_timeout(Duration::from_millis(200)),
        };
        match incoming {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Cmd::Toggle) => toggle(&player),
            Ok(Cmd::Seek(ratio)) => pending_seek = Some(ratio),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if status.lock().ok().is_some_and(|st| st.error.is_some()) {
            break;
        }
        if let Ok(session) = player.PlaybackSession() {
            if let Some(ratio) = pending_seek {
                if apply_seek(&session, ratio) {
                    pending_seek = None;
                }
            }
            publish(&status, &session);
        }
    }
    let _ = player.Pause();
    let _ = player.Close();
    mark_stopped(&status);
}

fn toggle(player: &MediaPlayer) {
    let Ok(session) = player.PlaybackSession() else {
        return;
    };
    let state = session.PlaybackState().unwrap_or(MediaPlaybackState::None);
    if state == MediaPlaybackState::Playing || state == MediaPlaybackState::Buffering {
        let _ = player.Pause();
        return;
    }
    if let (Ok(dur), Ok(pos)) = (session.NaturalDuration(), session.Position()) {
        if dur.Duration > 0 && pos.Duration + 5_000_000 >= dur.Duration {
            let _ = session.SetPosition(TimeSpan { Duration: 0 });
        }
    }
    let _ = player.Play();
}

fn apply_seek(session: &MediaPlaybackSession, ratio: f64) -> bool {
    let Ok(dur) = session.NaturalDuration() else {
        return false;
    };
    if dur.Duration <= 0 {
        return false;
    }
    let pos = (dur.Duration as f64 * ratio.clamp(0.0, 1.0)) as i64;
    session
        .SetPosition(TimeSpan {
            Duration: pos.min(dur.Duration),
        })
        .is_ok()
}

fn publish(status: &Mutex<AudioStatus>, session: &MediaPlaybackSession) {
    let Ok(mut st) = status.lock() else {
        return;
    };
    if st.error.is_some() {
        return;
    }
    if let Ok(dur) = session.NaturalDuration() {
        if dur.Duration > 0 {
            st.duration_ms = (dur.Duration.max(0) / 10_000) as u64;
        }
    }
    if let Ok(pos) = session.Position() {
        st.position_ms = (pos.Duration.max(0) / 10_000) as u64;
    }
    if let Ok(state) = session.PlaybackState() {
        st.playing = matches!(
            state,
            MediaPlaybackState::Playing | MediaPlaybackState::Buffering | MediaPlaybackState::Opening
        );
        st.ready = true;
    }
}

fn fail(status: &Mutex<AudioStatus>, err: impl std::fmt::Display) {
    let text = err.to_string();
    let mut message = if text.contains("无法播放") {
        text
    } else {
        format!("无法播放此音频：{text}")
    };
    if message.chars().count() > 180 {
        message = message.chars().take(180).collect();
        message.push('…');
    }
    if let Ok(mut st) = status.lock() {
        if st.error.is_none() {
            st.error = Some(message);
        }
        st.playing = false;
        st.ready = true;
    }
}

fn mark_stopped(status: &Mutex<AudioStatus>) {
    if let Ok(mut st) = status.lock() {
        st.stopped = true;
        st.playing = false;
        st.ready = true;
    }
}
