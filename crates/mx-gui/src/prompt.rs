//! Overwrite questions asked by extraction threads and answered in the UI.

use std::{
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};

use mx_core::{Entry, OverwriteAnswer, OverwritePrompt};

#[derive(Default)]
struct State {
    question: Option<(PathBuf, String)>,
    answer: Option<OverwriteAnswer>,
}

pub struct GuiPrompt {
    state: Mutex<State>,
    cv: Condvar,
    ctx: eframe::egui::Context,
}

impl GuiPrompt {
    pub fn new(ctx: eframe::egui::Context) -> GuiPrompt {
        GuiPrompt {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            ctx,
        }
    }

    /// The pending question: (existing file, archive member).
    pub fn pending(&self) -> Option<(PathBuf, String)> {
        self.state.lock().ok()?.question.clone()
    }

    /// Show the question without an extraction waiting on it (screenshots).
    pub fn show_for_test(&self, existing: PathBuf, member: String) {
        if let Ok(mut s) = self.state.lock() {
            s.question = Some((existing, member));
        }
    }

    pub fn answer(&self, a: OverwriteAnswer) {
        if let Ok(mut s) = self.state.lock() {
            s.question = None;
            s.answer = Some(a);
            self.cv.notify_all();
        }
    }
}

impl OverwritePrompt for GuiPrompt {
    fn ask(&self, existing: &Path, entry: &Entry) -> OverwriteAnswer {
        let Ok(mut s) = self.state.lock() else { return OverwriteAnswer::Cancel };
        s.answer = None;
        s.question = Some((existing.to_path_buf(), entry.path.clone()));
        self.ctx.request_repaint();
        while s.answer.is_none() {
            s = match self.cv.wait(s) {
                Ok(g) => g,
                Err(_) => return OverwriteAnswer::Cancel,
            };
        }
        s.answer.take().unwrap_or(OverwriteAnswer::Cancel)
    }
}
