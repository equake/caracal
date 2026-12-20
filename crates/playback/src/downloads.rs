//! Recordings kept as files, one at a time, so as to ask little of the device.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use nvr_core::Videos;
use nvr_device::{ChannelId, Device};
use tokio::runtime::Handle;

use crate::{Clip, Download, Progress};

/// In the names of files still being written, and of the parts kept beside them.
const PARTIAL: &str = ".part.mp4";

pub struct Downloads {
    runtime: Handle,
    videos: Videos,
    changed: Arc<dyn Fn() + Send + Sync>,
    current: Option<(Download, Job)>,
    waiting: VecDeque<Job>,
}

pub struct Job {
    pub device: Arc<dyn Device>,
    pub channel: ChannelId,
    pub clip: Clip,
    /// Of the file, without extension.
    pub name: String,
    /// As shown.
    pub what: String,
}

impl Downloads {
    /// `changed` is called from any thread when there is something for [`Self::advance`].
    pub fn new(
        runtime: Handle,
        videos: Videos,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        remove_partial(&videos.folder);
        Self { runtime, videos, changed: Arc::new(changed), current: None, waiting: [].into() }
    }

    /// After those asked before, unless it is one of them.
    pub fn add(&mut self, job: Job) {
        let same = |other: &Job| other.channel == job.channel && other.clip == job.clip;
        if self.current.as_ref().is_some_and(|(_, job)| same(job)) || self.waiting.iter().any(same)
        {
            return;
        }
        self.waiting.push_back(job);
        if self.current.is_none() {
            self.start_next();
        }
    }

    /// Gives up on the current one.
    pub fn cancel(&mut self) {
        self.current = None;
        self.start_next();
    }

    /// Goes on to the next one if the current one ended, and tells how it went: never
    /// [`Progress::Running`].
    pub fn advance(&mut self) -> Option<Progress> {
        let progress = self.current.as_ref()?.0.progress();
        if matches!(progress, Progress::Running(_)) {
            return None;
        }
        self.cancel();
        Some(progress)
    }

    /// What is being downloaded, and how much of it is done, from 0 to 1.
    pub fn current(&self) -> Option<(&str, f32)> {
        let (download, job) = self.current.as_ref()?;
        let done = match download.progress() {
            Progress::Running(done) => done,
            _ => 1.0,
        };
        Some((&job.what, done))
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    fn start_next(&mut self) {
        let Some(job) = self.waiting.pop_front() else { return };
        let folder = &self.videos.folder;
        // Without it, the download fails and says why.
        if let Err(e) = std::fs::create_dir_all(folder) {
            log::warn!("{}: {e}", folder.display());
        }
        let path = folder.join(format!("{}{PARTIAL}", job.name));
        let (keep, name) = (self.videos.keep.clone(), job.name.clone());
        let changed = self.changed.clone();
        let download = Download::start(
            &self.runtime,
            job.device.clone(),
            job.channel,
            job.clip.clone(),
            path,
            move |file| keep(&name, file),
            move || changed(),
        );
        self.current = Some((download, job));
    }
}

/// What a closed app left unfinished.
fn remove_partial(folder: &Path) {
    let partial = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().contains(PARTIAL);
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten().filter(partial) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
