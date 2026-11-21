//! Executes actions. Each trigger runs on its own thread, so a slow command or a
//! long sequence never blocks input handling or other keys.

use std::{
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};

use crate::{config::Action, keys};

pub fn spawn(label: String, action: Action) {
    let name = format!("action {label}");
    if let Err(e) = thread::Builder::new().name(name.clone()).spawn(move || {
        if let Err(e) = run(&action) {
            log::error!("{label}: {e:#}");
        }
    }) {
        log::error!("{name}: cannot spawn thread: {e}");
    }
}

fn run(action: &Action) -> Result<()> {
    match action {
        Action::Shell(cmd) => {
            log::info!("shell: {cmd}");
            // Waiting here reaps the child and lets sequences run steps in order.
            let status = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .stdin(Stdio::null())
                .status()
                .with_context(|| format!("spawning {cmd:?}"))?;
            if !status.success() {
                bail!("{cmd:?} exited with {status}");
            }
            Ok(())
        }
        Action::Keys { spec, combos } => {
            log::info!("keys: {spec}");
            keys::send(combos).with_context(|| format!("sending keys {spec:?}"))
        }
        Action::SleepMs(ms) => {
            thread::sleep(Duration::from_millis(*ms));
            Ok(())
        }
        Action::Sequence(steps) => {
            for step in steps {
                run(step)?;
            }
            Ok(())
        }
    }
}
