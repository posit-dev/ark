//
// events.rs
//
// Copyright (C) 2022 Posit Software, PBC. All rights reserved.
//
//

use amalthea::comm::variables_comm::Variable;
use once_cell::sync::Lazy;
use stdext::event::Event;

#[derive(Default)]
pub struct Events {
    pub environment_changed: Event<()>,
    /// Records of global variables whose pending object started loading.
    /// Emitted on the R thread.
    pub variables_loading: Event<Vec<Variable>>,
}

pub static EVENTS: Lazy<Events> = Lazy::new(Events::default);
