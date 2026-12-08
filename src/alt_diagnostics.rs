use crate::logging;
use std::sync::{mpsc, OnceLock};
use std::thread::{self, JoinHandle};

enum Event {
    Hook(&'static str),
    Engine(&'static str, &'static str),
    TaskShortcut(u64, crate::workflow::shortcut::Shortcut, &'static str, u64),
    Finish,
}

// Neither the input callback nor the scheduler waits for disk. Only static
// decision labels can be queued, never typed keys, titles or process names.
static EVENTS: OnceLock<mpsc::SyncSender<Event>> = OnceLock::new();

pub struct Session(Option<JoinHandle<()>>);

impl Session {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel(128);
        match thread::Builder::new()
            .name("alt-diagnostics".into())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    match event {
                        Event::Hook(label) => logging::log_event("left_alt", label),
                        Event::Engine(source, result) => logging::log_event(
                            "run_command",
                            &format!("source={source} result={result}"),
                        ),
                        Event::TaskShortcut(task, shortcut, result, wait_ms) => logging::log_event(
                            "task_shortcut",
                            &format!(
                                "task_id={task} shortcut={} event={result} wait_ms={wait_ms}",
                                shortcut.label()
                            ),
                        ),
                        Event::Finish => break,
                    }
                }
            }) {
            Ok(worker) => {
                if let Err(extra) = EVENTS.set(tx) {
                    drop(extra);
                    let _ = worker.join();
                    return Self(None);
                }
                Self(Some(worker))
            }
            Err(error) => {
                logging::log_error("alt_diagnostics", &error);
                Self(None)
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            if let Some(tx) = EVENTS.get() {
                let _ = tx.send(Event::Finish);
            }
            let _ = worker.join();
        }
    }
}

pub fn record(label: &'static str) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::Hook(label));
    }
}

pub fn engine(source: &'static str, result: &'static str) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::Engine(source, result));
    }
}

pub fn task_shortcut(
    task: u64,
    shortcut: crate::workflow::shortcut::Shortcut,
    result: &'static str,
    wait_ms: u64,
) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Event::TaskShortcut(task, shortcut, result, wait_ms));
    }
}
