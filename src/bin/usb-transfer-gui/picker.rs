//! Keep a single native sheet or desktop portal request open per app window.
//! Opening an item in the OS chooser adds it to the batch. Only Send offers it.
use super::OTHER_COMPUTER;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pick {
    Files,
    Folders,
    Destination,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Selection {
    Sources(Vec<PathBuf>, SourceKind),
    Destination(PathBuf),
}

/// Preserve what the chooser knows without doing filesystem I/O on the UI thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceKind {
    File,
    Folder,
    Unspecified,
}

type Dialog = Pin<Box<dyn Future<Output = Vec<PathBuf>>>>;

#[derive(Default)]
pub(super) struct NativePicker {
    active: Option<(Pick, Dialog)>,
    source_directory: Option<PathBuf>,
}

impl NativePicker {
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    pub fn open(&mut self, frame: &eframe::Frame, kind: Pick, destination: Option<&Path>) {
        if self.is_open() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new().set_parent(frame);
        let mut dialog = match kind {
            Pick::Files => dialog.set_title(format!("Choose files for {OTHER_COMPUTER}")),
            Pick::Folders => dialog.set_title(format!("Choose folders for {OTHER_COMPUTER}")),
            Pick::Destination => dialog
                .set_title("Choose where to save incoming files")
                .set_can_create_directories(true),
        };
        let start = match kind {
            Pick::Files | Pick::Folders => self.source_directory.as_deref(),
            Pick::Destination => destination,
        };
        if let Some(directory) = start {
            dialog = dialog.set_directory(directory);
        }
        self.active = Some((
            kind,
            Box::pin(async move {
                let handles = match kind {
                    Pick::Files => dialog.pick_files().await.unwrap_or_default(),
                    Pick::Folders => dialog.pick_folders().await.unwrap_or_default(),
                    Pick::Destination => dialog.pick_folder().await.into_iter().collect(),
                };
                handles.into_iter().map(PathBuf::from).collect()
            }),
        ));
    }

    pub fn poll(&mut self, repaint: &Waker) -> Option<Selection> {
        let (kind, dialog) = self.active.as_mut()?;
        let Poll::Ready(paths) = dialog.as_mut().poll(&mut Context::from_waker(repaint)) else {
            return None;
        };
        let kind = *kind;
        self.active = None;
        match kind {
            Pick::Destination => paths.into_iter().next().map(Selection::Destination),
            Pick::Files | Pick::Folders => {
                // For a folder selection, reopen its parent so its siblings are easy to add.
                self.source_directory = paths.first()?.parent().map(Path::to_owned);
                let source = if kind == Pick::Folders {
                    SourceKind::Folder
                } else {
                    SourceKind::File
                };
                Some(Selection::Sources(paths, source))
            }
        }
    }

    #[cfg(test)]
    pub(super) fn answer(&mut self, expected: Pick, paths: Vec<PathBuf>) {
        let (kind, dialog) = self.active.as_mut().expect("expected a native picker");
        assert_eq!(*kind, expected);
        *dialog = Box::pin(std::future::ready(paths));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    fn finish(picker: &mut NativePicker, kind: Pick, paths: &[&str]) -> Option<Selection> {
        let paths = paths.iter().map(PathBuf::from).collect();
        picker.active = Some((kind, Box::pin(ready(paths))));
        let result = picker.poll(Waker::noop());
        assert!(!picker.is_open());
        assert_eq!(picker.poll(Waker::noop()), None);
        result
    }

    #[test]
    fn multi_select_preserves_paths_and_keeps_source_and_receive_locations_separate() {
        let mut picker = NativePicker::default();
        let files = ["/Photos/summer trip.jpg", "/Photos/家族.png"];
        let folders = ["/Projects/one", "/Projects/two"];
        for (kind, names, parent, source) in [
            (Pick::Files, files, "/Photos", SourceKind::File),
            (Pick::Folders, folders, "/Projects", SourceKind::Folder),
        ] {
            assert_eq!(
                finish(&mut picker, kind, &names),
                Some(Selection::Sources(names.map(PathBuf::from).into(), source))
            );
            assert_eq!(picker.source_directory.as_deref(), Some(Path::new(parent)));
        }
        assert_eq!(
            finish(&mut picker, Pick::Destination, &["/Downloads"]),
            Some(Selection::Destination("/Downloads".into()))
        );
        assert_eq!(
            picker.source_directory.as_deref(),
            Some(Path::new("/Projects"))
        );
    }

    #[test]
    fn pending_and_canceled_choosers_leave_the_selection_alone() {
        let mut picker = NativePicker {
            active: Some((Pick::Files, Box::pin(pending()))),
            source_directory: Some("/Photos".into()),
        };
        assert_eq!(picker.poll(Waker::noop()), None);
        assert!(picker.is_open());
        for kind in [Pick::Files, Pick::Folders, Pick::Destination] {
            assert_eq!(finish(&mut picker, kind, &[]), None);
            assert_eq!(
                picker.source_directory.as_deref(),
                Some(Path::new("/Photos"))
            );
        }
    }
}
