//
// plots.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! The plots of the Plots pane in a suspend directory: `plots.json` and one
//! recording per plot in `plots/`. They are optional: a plot that can't be
//! saved or restored is left out, and never fails the suspend or restore.

use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::raii::RLocalInterruptsSuspended;
use serde::Deserialize;
use serde::Serialize;
use stdext::result::ResultExt;

use crate::console::Console;
use crate::modules::ARK_ENVS;
use crate::plots::graphics_device::PlotId;
use crate::plots::graphics_device::SuspendedPlot;
use crate::suspend::manifest;
use crate::suspend::stream::BYTES_WRITTEN;

const PLOTS_FILE: &str = "plots.json";
const PLOTS_DIR: &str = "plots";

#[derive(Serialize, Deserialize)]
struct PlotsFile {
    version: u32,
    /// Oldest first
    plots: Vec<SavedPlot>,
    /// The plot on the Ark device
    current: Option<PlotId>,
    /// The plots made of each kind, to number new plots
    kind_counters: HashMap<String, u32>,
}

#[derive(Serialize, Deserialize)]
struct SavedPlot {
    #[serde(flatten)]
    plot: SuspendedPlot,
    /// The recording, in `plots/`
    file: String,
}

/// Saves the plots, newest first, until they would exceed `max_bytes`.
/// Runs on the R thread.
pub(crate) fn save(dir: &Path, max_bytes: Option<u64>) -> anyhow::Result<()> {
    let device = Console::get().device_context();
    let plots = device.suspended_plots()?;
    if plots.is_empty() {
        return Ok(());
    }
    std::fs::create_dir(dir.join(PLOTS_DIR))?;

    let mut saved = vec![];
    for plot in plots.into_iter().rev() {
        let file = format!("{}.rds", saved.len() + 1);
        let path = dir.join(PLOTS_DIR).join(&file);

        let before = BYTES_WRITTEN.load(Ordering::Relaxed);
        let result = {
            let _interrupts = RLocalInterruptsSuspended::new(true);
            RFunction::from("suspend_save_plot")
                .add(plot.id.clone())
                .add(path.to_string_lossy().to_string())
                .call_in(ARK_ENVS.positron_ns)
        };
        if let Err(err) = result {
            log::warn!("Can't save plot {}: {err:?}", plot.id);
            std::fs::remove_file(&path).ok();
            continue;
        }

        let written = BYTES_WRITTEN.load(Ordering::Relaxed);
        if max_bytes.is_some_and(|max_bytes| written > max_bytes) {
            log::info!("Leaving out the oldest plots, which don't fit in the suspend size limit");
            std::fs::remove_file(&path)?;
            BYTES_WRITTEN.fetch_sub(written - before, Ordering::Relaxed);
            break;
        }

        saved.push(SavedPlot { plot, file });
    }
    saved.reverse();

    let current = device
        .current_plot()
        .filter(|current| saved.iter().any(|saved| saved.plot.id == *current));
    let file = PlotsFile {
        version: manifest::FORMAT_VERSION,
        plots: saved,
        current,
        kind_counters: device.kind_counters(),
    };
    manifest::write_json(&dir.join(PLOTS_FILE), &file)
}

/// Restores the plots and opens their comms. Recordings can't be replayed
/// with another R minor version, so then none are restored. Runs on the R
/// thread.
pub(crate) fn restore(dir: &Path, r_version: &str) -> anyhow::Result<()> {
    let path = dir.join(PLOTS_FILE);
    if !path.exists() {
        return Ok(());
    }

    let current_version: String =
        harp::parse_eval_base("as.character(getRversion())")?.try_into()?;
    if !same_minor(r_version, &current_version) {
        return Ok(());
    }

    let file: PlotsFile = manifest::read_json(&path)?;
    let plots = file
        .plots
        .into_iter()
        .filter_map(|saved| {
            let path = dir.join(PLOTS_DIR).join(&saved.file);
            RFunction::from("suspend_restore_plot")
                .add(saved.plot.id.clone())
                .add(path.to_string_lossy().to_string())
                .call_in(ARK_ENVS.positron_ns)
                .map_err(|err| anyhow::anyhow!("Can't restore plot {}: {err:?}", saved.plot.id))
                .log_err()?;
            Some(saved.plot)
        })
        .collect();

    let console = Console::get();
    Rc::clone(console.device_context()).restore_plots(
        plots,
        file.current,
        file.kind_counters,
        console,
    );
    Ok(())
}

fn same_minor(a: &str, b: &str) -> bool {
    a.split('.').take(2).eq(b.split('.').take(2))
}
