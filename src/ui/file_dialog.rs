//! Native file dialogs without freezing the window.
//!
//! `rfd`'s dialogs are synchronous: they block the calling thread until the
//! user answers. Called from the UI thread - which is where every "Browse..."
//! button and every context-menu Download lives - that parked the whole window
//! for as long as the dialog was open. On a desktop with no running
//! `xdg-desktop-portal` service the D-Bus call never answers at all, and the
//! window stayed frozen until the process was killed; that was observed while
//! testing the download menu.
//!
//! A dialog is requested here instead and runs on a worker thread. The UI asks
//! once per frame whether an answer has arrived, so it keeps painting, keeps
//! handling input, and the context menu that asked for the dialog can close.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// What a native dialog is being asked for.
#[derive(Clone, Debug)]
pub enum Request {
    /// Save one file, with a suggested name and a single extension filter.
    Save {
        title: String,
        file_name: String,
        extension: &'static str,
    },
    /// Pick one existing file.
    PickFile {
        title: String,
        /// `rfd` filter name and the patterns it accepts.
        filter: (&'static str, &'static [&'static str]),
    },
    /// Pick one folder.
    PickFolder { title: String },
}

/// What came back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Save(PathBuf),
    File(PathBuf),
    Folder(PathBuf),
    Cancelled,
}

/// One dialog in flight.
///
/// A dialog is answered once. `poll` takes the answer; after that the value is
/// inert, so a UI that forgets to drop it does not repeat the choice on the
/// next frame.
pub struct Pending {
    rx: Receiver<Answer>,
    /// An answer has been handed out; there is nothing more to say.
    done: bool,
}

impl Pending {
    /// Ask for a dialog. The worker thread is detached: it holds no handle on
    /// the window and its answer is simply ignored if nobody polls.
    pub fn start(request: Request) -> Self {
        let (tx, rx) = mpsc::channel();
        // Named, so a stack dump of a frozen window says what it was doing.
        let fallback = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("myterm-file-dialog".into())
            .spawn(move || {
                let answer = run(request);
                let _ = tx.send(answer);
            });
        if let Err(err) = spawned {
            log::warn!("could not start the file dialog: {err}");
            let _ = fallback.send(Answer::Cancelled);
        }
        Self { rx, done: false }
    }

    /// The answer, once there is one. Safe to call every frame.
    pub fn poll(&mut self) -> Option<Answer> {
        if self.done {
            return None;
        }
        match self.rx.try_recv() {
            Ok(answer) => {
                self.done = true;
                Some(answer)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // The worker ended without sending: a cancelled dialog, said
                // once. A UI that keeps polling must not see it again.
                self.done = true;
                Some(Answer::Cancelled)
            }
        }
    }
}

/// The blocking half, run on the worker thread.
fn run(request: Request) -> Answer {
    match request {
        Request::Save {
            title,
            file_name,
            extension,
        } => rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(file_name)
            .add_filter("File", &[extension])
            .save_file()
            .map(Answer::Save)
            .unwrap_or(Answer::Cancelled),
        Request::PickFile { title, filter } => rfd::FileDialog::new()
            .set_title(title)
            .add_filter(filter.0, filter.1)
            .pick_file()
            .map(Answer::File)
            .unwrap_or(Answer::Cancelled),
        Request::PickFolder { title } => rfd::FileDialog::new()
            .set_title(title)
            .pick_folder()
            .map(Answer::Folder)
            .unwrap_or(Answer::Cancelled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request that is never answered does not block `poll`.
    #[test]
    fn an_unanswered_dialog_does_not_block_the_frame() {
        let (tx, rx) = mpsc::channel::<Answer>();
        let mut pending = Pending { rx, done: false };
        // The first few frames see nothing and return immediately.
        for _ in 0..3 {
            assert_eq!(pending.poll(), None, "poll blocked or invented an answer");
        }
        // A worker that ends without answering reads as a cancel, not a hang.
        drop(tx);
        assert_eq!(pending.poll(), Some(Answer::Cancelled));
    }

    /// An answer is delivered exactly once.
    #[test]
    fn an_answer_is_delivered_once() {
        let (tx, rx) = mpsc::channel();
        let mut pending = Pending { rx, done: false };
        tx.send(Answer::Folder(PathBuf::from("/tmp"))).unwrap();
        assert_eq!(pending.poll(), Some(Answer::Folder(PathBuf::from("/tmp"))));
        assert_eq!(
            pending.poll(),
            None,
            "a consumed answer came back a second time"
        );
    }
}
