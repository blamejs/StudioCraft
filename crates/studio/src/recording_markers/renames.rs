//! `marker.rename`, with the files it writes again written on a `marker-rename` thread.
//!
//! A rename in an output that still runs, or whose file is being finished, takes effect at once.
//! One in a written timeline or session file reads and writes that file, so the studio starts it
//! on a thread of its own and hands out a [`PendingResult`]. The tick that finds the thread done
//! renames the marker in the session's list and delivers the result. One rename runs at a time,
//! and those asked for meanwhile wait and start in order, each from the names the one before it
//! left.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread::JoinHandle;

use serde_json::{Value, json};

use super::{InTake, Placed, Results, SessionMarker, rename_in_timeline};
use crate::{Notice, Studio, StudioError};

/// Renames that can wait for the running one.
pub(super) const MAX_WAITING: usize = 64;

/// What the error of a rename that no output made starts with, before the causes.
const NOT_RENAMED: &str = "the marker was not renamed";

/// The result of a command that ends later, such as a `marker.rename` that writes a file again.
#[derive(Debug)]
pub struct PendingResult(Receiver<Result<Value, String>>);

impl PendingResult {
    /// A result to come, and where it is sent once.
    pub fn channel() -> (SyncSender<Result<Value, String>>, PendingResult) {
        let (reply, result) = sync_channel(1);
        (reply, PendingResult(result))
    }

    /// The result, or `None` while the command runs. An error when the studio has closed without
    /// delivering it.
    pub fn try_take(&self) -> Option<Result<Value, String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("the studio closed before the command ended".into())),
        }
    }
}

/// A rename of a marker in a written timeline file.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct InTimeline {
    pub path: PathBuf,
    /// The `marked_range` of each marker as the file was written.
    pub ranges: Arc<[Value]>,
    pub index: usize,
    pub old: String,
}

/// What each output did: `None` for one that does not hold the marker, or whose file is still to
/// be written.
#[derive(Default)]
struct Done {
    recording: Option<Result<(), String>>,
    stream_copy: Option<Result<(), String>>,
    audio_tracks: Option<Result<(), String>>,
}

/// The files a rename writes again.
struct Files {
    recording: Option<InTimeline>,
    stream_copy: Option<InTimeline>,
    take: Option<InTake>,
    name: String,
}

impl Files {
    fn is_empty(&self) -> bool {
        self.recording.is_none() && self.stream_copy.is_none() && self.take.is_none()
    }

    /// Write each file again with the new name. Runs on the `marker-rename` thread.
    fn write(self) -> Done {
        let timeline = |t: InTimeline| rename_in_timeline(&t.path, &t.ranges, t.index, &t.old, &self.name);
        Done {
            recording: self.recording.map(timeline),
            stream_copy: self.stream_copy.map(timeline),
            audio_tracks: self.take.map(|t| t.markers.rename(t.number, &t.name, &self.name).map_err(|e| e.to_string())),
        }
    }
}

/// A rename that has reached the outputs that still run.
struct Started {
    /// The session of the marker, and the marker as it was listed then.
    session: u64,
    marker: SessionMarker,
    name: String,
    done: Done,
}

/// A rename whose files are being written.
struct Running {
    started: Started,
    /// What the thread did, sent once its files are written.
    written: Receiver<Done>,
    job: JoinHandle<()>,
    reply: SyncSender<Result<Value, String>>,
}

/// A rename that waits for the running one.
struct Asked {
    session: u64,
    index: usize,
    name: String,
    reply: SyncSender<Result<Value, String>>,
}

/// The rename whose files are being written, and those that wait for it.
#[derive(Default)]
pub(super) struct Renames {
    running: Option<Running>,
    waiting: VecDeque<Asked>,
    /// Holds the next rename's thread back until something is sent or the sender is dropped.
    #[cfg(test)]
    pub(super) gate: Option<Receiver<()>>,
    /// Told once the next rename's thread has handed over what it did.
    #[cfg(test)]
    pub(super) handed_over: Option<SyncSender<()>>,
}

#[cfg(test)]
impl Renames {
    /// The renames that wait for the running one.
    pub(super) fn waiting(&self) -> usize {
        self.waiting.len()
    }
}

impl SessionMarker {
    /// Note that the marker was renamed to `name` in each output that `results` reports as done.
    /// Returns the marker as `marker.list` lists it, with each output's result. When no output
    /// renamed it, the marker keeps its name and the error names each cause.
    pub(super) fn renamed(&mut self, name: String, results: Results) -> Result<Value, String> {
        let done = |p: &Placed| matches!(p, Placed::Kept(_));
        if !results.named().iter().any(|(_, p)| done(p)) {
            return Err(super::not_done(NOT_RENAMED, &results)
                .unwrap_or_else(|| format!("no recording, stream copy or take of audio tracks holds marker {}", self.index)));
        }
        if let Some(r) = self.in_recording.as_mut().filter(|_| done(&results.recording)) {
            r.name.clone_from(&name);
        }
        if let Some(r) = self.in_copy.as_mut().filter(|_| done(&results.stream_copy)) {
            r.name.clone_from(&name);
        }
        if let Some(t) = self.in_take.as_mut().filter(|_| done(&results.audio_tracks)) {
            t.name.clone_from(&name);
        }
        self.name = name;
        Ok(results.into_json(self.json()))
    }
}

impl Studio {
    /// Rename the session's marker `index` (from 1) to `name` in each output that holds it, for
    /// `marker.rename`. An output that does not rename it is reported, and the other keeps the
    /// new name. An output that already gives the marker that name is not written again. When a
    /// file has to be written, or another rename still writes one, the result comes later:
    /// [`Studio::take_pending_result`] hands it out, and this returns
    /// `{"index", "name", "pending": true}`.
    pub(crate) fn rename_marker(&mut self, index: usize, name: String) -> Result<Value, StudioError> {
        self.sync_recording_markers();
        self.note_stream_copy();
        self.recording_markers.session.get(index).map_err(StudioError::Output)?;
        let later = json!({"index": index, "name": name, "pending": true});
        let (reply, result) = PendingResult::channel();
        if self.recording_markers.renames.running.is_some() || !self.recording_markers.renames.waiting.is_empty() {
            let session = self.recording_markers.session.number;
            let waiting = &mut self.recording_markers.renames.waiting;
            if waiting.len() >= MAX_WAITING {
                return Err(StudioError::Output(format!("{MAX_WAITING} renames are waiting to be written")));
            }
            waiting.push_back(Asked { session, index, name, reply });
        } else {
            let (started, files) = self.start_marker_rename(index, name).map_err(StudioError::Output)?;
            if files.is_empty() {
                return self.end_marker_rename(started, Done::default()).map(|(v, _)| v).map_err(StudioError::Output);
            }
            self.write_marker_rename(started, files, reply);
        }
        self.pending_result = Some(result);
        Ok(later)
    }

    /// Rename the marker in the outputs that still run or finish their files, and find the files
    /// to write again for the others. The stream's copy has been noted
    /// ([`Studio::note_stream_copy`]), which can start a rename itself.
    fn start_marker_rename(&mut self, index: usize, name: String) -> Result<(Started, Files), String> {
        let session = self.recording_markers.session.number;
        let marker = self.recording_markers.session.get(index)?.clone();
        let mut done = Done::default();
        let mut files = Files { recording: None, stream_copy: None, take: None, name: name.clone() };
        if let (Some(r), Some(_)) = (&marker.in_recording, marker.recording) {
            (done.recording, files.recording) = now_or_in_file(self.rename_recording_marker(r, &name));
        }
        if let (Some(r), Some(_)) = (&marker.in_copy, marker.stream_copy) {
            (done.stream_copy, files.stream_copy) = now_or_in_file(self.rename_recording_marker(r, &name));
        }
        if let (Some(t), Some(_)) = (&marker.in_take, marker.audio_tracks) {
            // A running take holds the name it was given; an ended take's file is checked.
            let renamed = if t.name == name && !t.markers.ended() && t.markers.lists(t.number) {
                Ok(true)
            } else {
                t.markers.rename_running(t.number, &name)
            };
            (done.audio_tracks, files.take) = now_or_in_file(renamed.map(|queued| (!queued).then(|| t.clone())).map_err(|e| e.to_string()));
        }
        Ok((Started { session, marker, name, done }, files))
    }

    /// Write `files` on a thread, and deliver the result to `reply` once a tick finds it done.
    fn write_marker_rename(&mut self, started: Started, files: Files, reply: SyncSender<Result<Value, String>>) {
        #[cfg(test)]
        let (gate, handed_over) = (self.recording_markers.renames.gate.take(), self.recording_markers.renames.handed_over.take());
        let (send, written) = sync_channel(1);
        // What to report when the thread does not start.
        let held = (files.recording.is_some(), files.stream_copy.is_some(), files.take.is_some());
        let job = std::thread::Builder::new().name("marker-rename".into()).spawn(move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            // The studio keeps the receiver until it has joined this thread.
            let _ = send.send(files.write());
            #[cfg(test)]
            if let Some(handed_over) = handed_over {
                let _ = handed_over.send(());
            }
        });
        match job {
            Ok(job) => self.recording_markers.renames.running = Some(Running { started, written, job, reply }),
            Err(e) => {
                let failed = |file: bool| file.then(|| Err(format!("the rename could not start: {e}")));
                let done = Done { recording: failed(held.0), stream_copy: failed(held.1), audio_tracks: failed(held.2) };
                let result = self.end_marker_rename(started, done);
                self.deliver_marker_rename(result, &reply);
            }
        }
    }

    /// Note what the outputs did with a rename: `started` in those that still ran, `written` in
    /// the files written since. The marker of a session that a new one has replaced is no longer
    /// listed; its result is reported all the same. With a result comes a notice when an output
    /// did not rename it.
    fn end_marker_rename(&mut self, started: Started, written: Done) -> Result<(Value, Option<Notice>), String> {
        let Started { session, mut marker, name, done } = started;
        let listed = &mut self.recording_markers.session;
        let marker = match marker.index.checked_sub(1).and_then(|i| listed.markers.get_mut(i)) {
            Some(m) if listed.number == session => m,
            _ => &mut marker,
        };
        let placed = |seconds: Option<f64>, did: Option<Result<(), String>>| match (seconds, did) {
            (Some(seconds), Some(Ok(()))) => Placed::Kept(seconds),
            (Some(_), Some(Err(e))) => Placed::Failed(e),
            _ => Placed::Off,
        };
        let results = Results {
            recording: placed(marker.recording, written.recording.or(done.recording)),
            stream_copy: placed(marker.stream_copy, written.stream_copy.or(done.stream_copy)),
            audio_tracks: placed(marker.audio_tracks, written.audio_tracks.or(done.audio_tracks)),
        };
        let some_failed = super::not_done(NOT_RENAMED, &results);
        let result = marker.renamed(name, results)?;
        Ok((result, some_failed.map(|e| Notice::new("The marker was not renamed in every file: {error}", vec![("error", causes(&e))], true))))
    }

    /// Hand `result` to the caller that waits for it, and show an error, or the notice about the
    /// outputs that did not rename the marker, too.
    fn deliver_marker_rename(&mut self, result: Result<(Value, Option<Notice>), String>, reply: &SyncSender<Result<Value, String>>) {
        let result = match result {
            Ok((value, notice)) => {
                self.notices.extend(notice);
                Ok(value)
            }
            Err(e) => {
                self.notices.push(Notice::new("The marker was not renamed: {error}", vec![("error", causes(&e))], true));
                Err(e)
            }
        };
        // The caller may have stopped waiting.
        let _ = reply.try_send(result);
    }

    /// Deliver the rename whose files have been written and start the next one. With `wait`, wait
    /// for the running rename and every one after it.
    pub(crate) fn poll_marker_renames(&mut self, wait: bool) {
        while self.poll_marker_rename(wait) && wait {}
    }

    /// Deliver the running rename, waiting for it with `wait`, and start the next one. Whether a
    /// rename is left.
    fn poll_marker_rename(&mut self, wait: bool) -> bool {
        self.end_written_marker_rename(wait);
        self.start_waiting_marker_renames();
        if wait && self.recording_markers.renames.running.is_none() && !self.recording_markers.renames.waiting.is_empty() {
            // The first one waits for its timeline to be written.
            self.report_marker_files(true);
            self.start_waiting_marker_renames();
        }
        self.recording_markers.renames.running.is_some() || !self.recording_markers.renames.waiting.is_empty()
    }

    /// Deliver the running rename once its files are written, or with `wait` wait for them.
    fn end_written_marker_rename(&mut self, wait: bool) {
        let mut written = None;
        let ended = self.recording_markers.renames.running.take_if(|r| {
            // A thread that ended without a result has closed the channel.
            written = if wait { r.written.recv().ok() } else { r.written.try_recv().ok() };
            wait || written.is_some() || r.job.is_finished()
        });
        if let Some(Running { started, job, reply, written: late }) = ended {
            let _ = job.join();
            let written = written.or_else(|| late.try_recv().ok());
            let files = &started.done;
            // The outputs without a result yet are the ones whose files the thread wrote.
            let unknown = |did: &Option<Result<(), String>>| did.is_none().then(|| Err("the file could not be written again".to_string()));
            let ended_early = || Done {
                recording: unknown(&files.recording),
                stream_copy: unknown(&files.stream_copy),
                audio_tracks: unknown(&files.audio_tracks),
            };
            let written = written.unwrap_or_else(ended_early);
            let result = self.end_marker_rename(started, written);
            self.deliver_marker_rename(result, &reply);
        }
    }

    /// Whether the timeline that holds the marker of the first rename that waits is being written:
    /// the rename then goes on waiting, and finds the file once it is saved.
    fn first_waits_for_its_timeline(&self) -> bool {
        let rm = &self.recording_markers;
        let Some(asked) = rm.renames.waiting.front().filter(|a| a.session == rm.session.number) else { return false };
        let Ok(marker) = rm.session.get(asked.index) else { return false };
        [&marker.in_recording, &marker.in_copy].into_iter().flatten().any(|r| rm.writes.iter().any(|(recording, _)| *recording == r.recording))
    }

    /// Start the renames that wait, up to the first one that writes a file or whose timeline is
    /// still being written.
    fn start_waiting_marker_renames(&mut self) {
        while self.recording_markers.renames.running.is_none() && !self.recording_markers.renames.waiting.is_empty() {
            if self.first_waits_for_its_timeline() {
                return;
            }
            // This can poll the renames too, and so start one or put another one first.
            self.note_stream_copy();
            if self.recording_markers.renames.running.is_some() || self.first_waits_for_its_timeline() {
                return;
            }
            let Some(Asked { session, index, name, reply }) = self.recording_markers.renames.waiting.pop_front() else { return };
            let result = if session != self.recording_markers.session.number {
                Err(format!("{NOT_RENAMED} (a new session has started)"))
            } else {
                match self.start_marker_rename(index, name) {
                    Ok((started, files)) if files.is_empty() => self.end_marker_rename(started, Done::default()),
                    Ok((started, files)) => {
                        self.write_marker_rename(started, files, reply);
                        continue;
                    }
                    Err(e) => Err(e),
                }
            };
            self.deliver_marker_rename(result, &reply);
        }
    }

    /// The result of the last command, when that command ends later. The command then returned a
    /// value with `"pending": true`.
    pub fn take_pending_result(&mut self) -> Option<PendingResult> {
        self.pending_result.take()
    }

    /// Wait until the command of `result` has ended, for a studio without a window.
    pub fn wait_for_result(&mut self, result: &PendingResult) -> Result<Value, StudioError> {
        loop {
            if let Some(result) = result.try_take() {
                return result.map_err(StudioError::Output);
            }
            // The last rename can end in this step, and its result is then there.
            if !self.poll_marker_rename(true) {
                return result.try_take().unwrap_or_else(|| Err("the command did not end".into())).map_err(StudioError::Output);
            }
        }
    }
}

/// The causes that `error` names in parentheses after [`NOT_RENAMED`], or `error` itself.
fn causes(error: &str) -> String {
    let causes = error.strip_prefix(NOT_RENAMED).and_then(|e| e.strip_prefix(" (")).and_then(|e| e.strip_suffix(')'));
    causes.unwrap_or(error).to_string()
}

/// What an output did with a rename: done now with its result, or a file to write again.
fn now_or_in_file<F>(renamed: Result<Option<F>, String>) -> (Option<Result<(), String>>, Option<F>) {
    match renamed {
        Ok(None) => (Some(Ok(())), None),
        Ok(Some(file)) => (None, Some(file)),
        Err(e) => (Some(Err(e)), None),
    }
}
