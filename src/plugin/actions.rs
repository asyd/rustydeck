//! Built-in plugin behind the plain action fields of the config:
//! keys `on_press` / `on_release`, dials `cw` / `ccw` / `press`.

use anyhow::Result;

use super::{Ctx, Event, Plugin};
use crate::{actions, config::Action};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionSet {
    pub press: Option<Action>,
    pub release: Option<Action>,
    pub cw: Option<Action>,
    pub ccw: Option<Action>,
}

pub struct ActionsPlugin {
    set: ActionSet,
}

impl ActionsPlugin {
    pub fn new(set: ActionSet) -> Self {
        Self { set }
    }
}

impl Plugin for ActionsPlugin {
    fn handle(&mut self, event: Event, _ctx: &Ctx) -> Result<()> {
        let (action, times, label) = match event {
            Event::Press => (&self.set.press, 1, "press"),
            Event::Release => (&self.set.release, 1, "release"),
            Event::Turn(n) if n > 0 => (&self.set.cw, n.unsigned_abs(), "cw"),
            Event::Turn(n) => (&self.set.ccw, n.unsigned_abs(), "ccw"),
            Event::DialsReleased => return Ok(()),
        };
        // Actions run on their own threads (they may block); one run per detent.
        if let Some(action) = action {
            for _ in 0..times {
                actions::spawn(label.to_owned(), action.clone());
            }
        }
        Ok(())
    }
}
