use amalthea::comm::base_comm::JsonRpcErrorCode;
use amalthea::comm::plot_comm::PlotBackendReply;
use amalthea::comm::plot_comm::PlotSize;
use amalthea::fixtures::dummy_frontend::ExecuteRequestOptions;
use amalthea::wire::execute_request::ExecuteRequestPositron;
use amalthea::wire::execute_request::JupyterPositronLocation;
use amalthea::wire::execute_request::JupyterPositronPosition;
use amalthea::wire::execute_request::JupyterPositronRange;
use amalthea::wire::jupyter_message::Message;
use amalthea::wire::status::ExecutionState;
use ark_test::comm::RECV_TIMEOUT;
use ark_test::DummyArkFrontend;
use ark_test::SourceFile;
use base64::prelude::*;

/// Default DPI, matching the constant in graphics_device.rs.
const DEFAULT_DPI: f64 = 96.0;

/// Extract pixel dimensions (width, height) from base64-encoded PNG data.
fn png_dimensions(base64_data: &str) -> (u32, u32) {
    // The base64 data may contain newlines or use non-padded encoding
    let cleaned: String = base64_data.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = BASE64_STANDARD
        .decode(&cleaned)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(&cleaned))
        .expect("Failed to decode base64 PNG data");
    // Validate PNG signature and minimum size for IHDR
    let png_signature: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    assert!(bytes.len() >= 24);
    assert_eq!(bytes[..8], png_signature);
    // PNG IHDR: 8-byte signature, 4-byte chunk length, 4-byte "IHDR", then width (4) and height (4)
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width, height)
}

#[test]
fn test_basic_plot() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_plots_in_a_loop() {
    let frontend = DummyArkFrontend::lock();

    let code = r#"
for (i in 1:5) {
  plot(i)
}"#;

    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_plot_with_graphics_device_swap() {
    let frontend = DummyArkFrontend::lock();

    let code = r#"
plot(1:5)

# Swap devices, "deactivating" our ark graphics device
# Specify a tempfile() so we can clean it up later
temp_file <- tempfile(fileext = ".png")
grDevices::png(temp_file)

# Turn the png device back off, "activating" our ark graphics device
# Returns the new current device
capture <- dev.off()

plot(6:10)

# Clean up the temporary file and suppress any output
if (file.exists(temp_file)) {
    invisible(file.remove(temp_file))
}
"#;

    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_plot_with_par_and_plot_updates() {
    let frontend = DummyArkFrontend::lock();

    let code = r#"
par(mfrow = c(3, 1))

plot(1:3)
plot(4:6)
plot(7:9)
plot(10:12)

par(mfrow = c(1, 1))
"#;

    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    frontend.recv_iopub_display_data();
    frontend.recv_iopub_update_display_data();
    frontend.recv_iopub_update_display_data();
    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_graphics_device_initialization() {
    let frontend = DummyArkFrontend::lock();

    // On startup we are in the interactive list, but not current device
    let code = "'.ark.graphics.device' %in% grDevices::deviceIsInteractive()";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] TRUE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // The current device is `"null device"`
    let code = ".Device";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] \"null device\"");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // The current `"null device"` is not interactive
    let code = "grDevices::dev.interactive()";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] FALSE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // But `orNone = TRUE` looks at `options(device =)` in this case, which
    // we set to us, so this works (and is used by `demo(graphics)`)
    let code = "grDevices::dev.interactive(orNone = TRUE)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] TRUE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // Now simulate the user creating a plot, which makes us the current graphics device
    let code = "x <- .ark.graphics.device(); grDevices::dev.interactive()";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] TRUE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_ragg_is_used_by_default() {
    let frontend = DummyArkFrontend::lock();

    if !frontend.is_installed("ragg") {
        report_skipped("test_ragg_is_used_by_default", "ragg");
        return;
    }

    // We install ragg on CI, but developers may not have it locally
    let code = ".ps.internal(use_ragg())";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] TRUE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

#[test]
fn test_inability_to_load_ragg_falls_back_to_base_graphics() {
    // https://github.com/posit-dev/ark/issues/917
    let frontend = DummyArkFrontend::lock();

    if !frontend.is_installed("ragg") {
        report_skipped("test_ragg_is_used_by_default", "ragg");
        return;
    }

    // Mock `loadNamespace()` with a version that will fail on ragg
    let code = r#"
oldLoadNamespace <- base::loadNamespace
unlockBinding("loadNamespace", .BaseNamespaceEnv)

newLoadNamespace <- function(package, ...) {
  if (identical(package, "ragg")) {
    stop("Can't load ragg")
  }
  oldLoadNamespace(package, ...)
}

assign("loadNamespace", newLoadNamespace, envir = .BaseNamespaceEnv)
lockBinding("loadNamespace", .BaseNamespaceEnv)
    "#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // ragg is installed on CI, so our graphics code should try and use it,
    // but should fail when loading the package and should fall back to base R graphics
    let code = ".ps.internal(use_ragg())";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    assert_eq!(frontend.recv_iopub_execute_result(), "[1] FALSE");
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);
}

fn report_skipped(f: &str, pkg: &str) {
    println!("Skipping `{f}()`. {pkg} is not installed.");
}

/// Test that plots receive a unique display_id that can be used for plot attribution.
///
/// This test verifies that:
/// 1. When a plot is created via execute_request, a display_data message is sent
/// 2. The display_data contains a valid display_id in the transient field
/// 3. The display_id is unique per plot
///
/// Note: Full GetMetadata RPC testing requires a Positron frontend with UI comm connected,
/// which enables dynamic plots. In the standard Jupyter frontend used by tests, plots use
/// the Jupyter protocol which sends display_data but doesn't create plot comm sockets.
#[test]
fn test_plot_has_display_id() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    // Receive display data and verify it has a display_id
    let display_id = frontend.recv_iopub_display_data_id();

    // Verify the display_id is non-empty (it's a UUID-like string)
    assert!(!display_id.is_empty());

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // Create a second plot and verify it gets a different display_id
    let code2 = "plot(1:5)";
    frontend.send_execute_request(code2, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input2 = frontend.recv_iopub_execute_input();
    assert_eq!(input2.code, code2);

    let display_id2 = frontend.recv_iopub_display_data_id();

    // Verify the second plot has a different display_id
    assert!(!display_id2.is_empty());
    assert_ne!(display_id, display_id2);

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input2.execution_count);
}

/// Test that plot metadata contains the correct execution_id.
///
/// This test verifies that when a plot is created, its metadata is stored
/// with the correct execution_id matching the execute_request that produced it.
/// The metadata is queried using the display_id from the display_data message.
#[test]
fn test_plot_get_metadata() {
    let frontend = DummyArkFrontend::lock();

    // Execute code that creates a plot
    let code = "plot(1:10)";
    let msg_id = frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    // Receive display data and get the display_id
    let display_id = frontend.recv_iopub_display_data_id();
    assert!(!display_id.is_empty());

    frontend.recv_iopub_idle();
    assert_eq!(frontend.recv_shell_execute_reply(), input.execution_count);

    // Query the metadata using the display_id
    let query_code = format!(".ps.graphics.get_metadata('{display_id}')");
    frontend.send_execute_request(&query_code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // The result is a named list printed as:
    // $name
    // [1] "plot 1"
    //
    // $kind
    // [1] "plot"
    //
    // $execution_id
    // [1] "<msg_id>"
    //
    // $code
    // [1] "plot(1:10)"

    // Verify execution_id matches the msg_id of the execute_request
    assert!(result.contains(&format!("$execution_id\n[1] \"{msg_id}\"")));
    assert!(result.contains(&format!("$code\n[1] \"{code}\"")));
    assert!(result.contains("$kind\n[1] \"plot\""));
}

/// Test that plot metadata includes origin when code_location is provided.
///
/// This test verifies that when an execute_request includes a `positron.code_location`,
/// the resulting plot's metadata includes the origin URI.
#[test]
fn test_plot_get_metadata_with_origin() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    let origin_uri = "file:///path/to/analysis.R";

    // Send execute_request with a code_location
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            code_location: Some(JupyterPositronLocation {
                uri: origin_uri.to_string(),
                range: JupyterPositronRange {
                    start: JupyterPositronPosition {
                        line: 5,
                        character: 0,
                    },
                    end: JupyterPositronPosition {
                        line: 5,
                        character: 10,
                    },
                },
            }),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();

    let input = frontend.recv_iopub_execute_input();
    assert_eq!(input.code, code);

    // Receive display data and get the display_id
    let display_id = frontend.recv_iopub_display_data_id();
    assert!(!display_id.is_empty());

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Query the metadata using the display_id
    let query_code = format!(".ps.graphics.get_metadata('{display_id}')");
    frontend.send_execute_request(&query_code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Verify origin_uri is present in the metadata
    assert!(result.contains(&format!("$origin_uri\n[1] \"{origin_uri}\"")));
}

/// Test that plots are emitted when created inside source().
///
/// This test verifies that when an R file containing plot() is sourced,
/// the plot is still emitted as display_data on the IOPub channel.
#[test]
fn test_plot_from_source() {
    let frontend = DummyArkFrontend::lock();

    let file = SourceFile::new("plot(1:10)\n");

    let code = format!("source('{}')", file.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // The sourced file creates a plot, so we should receive display_data
    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that multiple plots are emitted when created inside source().
#[test]
fn test_multiple_plots_from_source() {
    let frontend = DummyArkFrontend::lock();

    let file = SourceFile::new("plot(1:10)\nplot(1:5)\nplot(1:3)\n");

    let code = format!("source('{}')", file.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // All three plots should be emitted as display_data
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_display_data();

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that plots are emitted during source() in dynamic plots mode (Positron).
///
/// When the UI comm is connected, plots use the Positron comm protocol
/// (CommOpen) instead of Jupyter's display_data. This test verifies that
/// plots created inside source() are properly emitted via comm protocol.
#[test]
fn test_plot_from_source_dynamic() {
    let frontend = DummyArkFrontend::lock();

    // Open a UI comm to enable dynamic plots (Positron mode).
    // This triggers some comm messages (prompt refresh, etc.) that we need to
    // drain before proceeding.
    frontend.open_ui_comm();

    // Test source() with a plot in dynamic mode
    let file = SourceFile::new("plot(1:10)\n");

    let code = format!("source('{}')", file.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());

    // In dynamic plots mode, the plot should arrive as a CommOpen.
    // The UI comm also sends CommMsg events (busy, etc.) that we need to skip.
    let deadline = std::time::Instant::now() + RECV_TIMEOUT;
    let mut got_plot_comm = false;
    let mut got_idle = false;

    while !got_plot_comm || !got_idle {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let Some(msg) = frontend.recv_iopub_with_timeout(remaining) else {
            panic!(
                "Timed out waiting for plot (got_plot_comm={got_plot_comm}, got_idle={got_idle})"
            );
        };
        match msg {
            amalthea::wire::jupyter_message::Message::CommOpen(data) => {
                assert_eq!(data.content.target_name, "positron.plot");
                got_plot_comm = true;
            },
            amalthea::wire::jupyter_message::Message::Status(data)
                if data.content.execution_state == amalthea::wire::status::ExecutionState::Idle =>
            {
                got_idle = true;
            },
            // Skip CommMsg (UI comm events), Status(Busy), ExecuteInput, Stream, etc.
            _ => {},
        }
    }
    frontend.recv_shell_execute_reply();
}

/// Test that nested source() calls attribute plots to the correct file.
///
/// When file A sources file B, and file B creates a plot, the plot's origin
/// should point to file B (the innermost source context), not file A.
/// This verifies that the source context stack correctly tracks nesting.
#[test]
fn test_plot_source_context_stacking() {
    let frontend = DummyArkFrontend::lock();

    // File B creates a plot
    let file_b = SourceFile::new("plot(1:10)\n");

    // File A sources file B, then creates its own plot
    let file_a_code = format!("source('{}')\nplot(1:5)\n", file_b.path);
    let file_a = SourceFile::new(&file_a_code);

    // Source file A from the console
    let code = format!("source('{}')", file_a.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // First plot (from file B, sourced by file A)
    let display_id_b = frontend.recv_iopub_display_data_id();
    assert!(!display_id_b.is_empty());

    // Second plot (from file A itself)
    let display_id_a = frontend.recv_iopub_display_data_id();
    assert!(!display_id_a.is_empty());

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Query metadata for the first plot (created by file B)
    let query_b = format!(".ps.graphics.get_metadata('{display_id_b}')");
    frontend.send_execute_request(&query_b, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result_b = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // The origin_uri should point to file B, not file A
    assert!(result_b.contains(&format!("$origin_uri\n[1] \"{}\"", file_b.uri_id)));
    assert!(!result_b.contains(&file_a.uri_id));

    // Query metadata for the second plot (created by file A)
    let query_a = format!(".ps.graphics.get_metadata('{display_id_a}')");
    frontend.send_execute_request(&query_a, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result_a = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // The origin_uri should point to file A
    assert!(result_a.contains(&format!("$origin_uri\n[1] \"{}\"", file_a.uri_id)));
}

/// Plots created by `source()` retain the file origin while `dev.hold()`
/// defers processing until after `source()` returns.
///
/// Pages keep their unsent changes while the hold is active, so origin capture
/// can't wait for a page to go from no changes to changes.
#[test]
fn test_plot_origin_survives_hold_across_source() {
    let frontend = DummyArkFrontend::lock();

    // Deferring the notification until after `source()` returns removes the
    // source context that fallback capture would otherwise use.
    let file = SourceFile::new("invisible(dev.hold())\nplot(1:5)\nplot(1:3)\n");

    let code = format!("source('{}')", file.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Release the hold after `source()` has returned.
    frontend.send_execute_request("invisible(dev.flush())", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let display_id = frontend.recv_iopub_display_data_id();
    assert!(!display_id.is_empty());
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    let query = format!(".ps.graphics.get_metadata('{display_id}')");
    frontend.send_execute_request(&query, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    assert!(result.contains(&format!("$origin_uri\n[1] \"{}\"", file.uri_id)));
}

/// Origins are page-scoped, so an unconsumed `source()` origin from an update
/// cannot be attributed to a later page.
#[test]
fn test_plot_origin_is_not_reused_across_pages() {
    let frontend = DummyArkFrontend::lock();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Updates do not store metadata, leaving this page's source origin unconsumed.
    let file = SourceFile::new("points(2, 2)\n");
    let code = format!("source('{}')", file.path);
    frontend.send_execute_request(&code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_update_display_data();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    let code = "plot(1:5)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let display_id = frontend.recv_iopub_display_data_id();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    let query = format!(".ps.graphics.get_metadata('{display_id}')");
    frontend.send_execute_request(&query, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    assert!(result.contains(&format!("$code\n[1] \"{code}\"")));
    assert!(!result.contains(&file.uri_id));
}

/// Test that plots rendered with fig-width/fig-height metadata produce
/// a PNG at the expected pixel dimensions (inches * 96 DPI).
#[test]
fn test_plot_with_fig_size_metadata() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(5.0),
            fig_height: Some(4.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 5 inches * DPI, 4 inches * DPI
    assert_eq!(width, (5.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (4.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that a lone fig-width is respected, with the height falling back to
/// the Quarto default of 5 inches (posit-dev/positron#15259).
#[test]
fn test_plot_with_lone_fig_width_metadata() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(2.0),
            // Positron sends the output width alongside the cell options;
            // the requested fig size should win over it
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 2 inches * DPI, 5 inches (default) * DPI
    assert_eq!(width, (2.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (5.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that a lone fig-height is respected, with the width falling back to
/// the Quarto default of 7 inches (posit-dev/positron#15259).
#[test]
fn test_plot_with_lone_fig_height_metadata() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_height: Some(2.0),
            // Positron sends the output width alongside the cell options;
            // the requested fig size should win over it
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 7 inches (default) * DPI, 2 inches * DPI
    assert_eq!(width, (7.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (2.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Verifies that a HiDPI plot reports logical dimensions in `display_data`
/// metadata while the PNG uses physical pixel dimensions.
#[test]
fn test_plot_with_pixel_ratio_reports_logical_size_in_metadata() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(4.0),
            fig_height: Some(3.0),
            output_pixel_ratio: Some(2.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    let logical_width = (4.0 * DEFAULT_DPI).round() as u32;
    let logical_height = (3.0 * DEFAULT_DPI).round() as u32;

    // A 2x pixel ratio doubles the PNG's physical dimensions.
    assert_eq!(width, logical_width * 2);
    assert_eq!(height, logical_height * 2);

    // The metadata preserves the requested logical dimensions.
    let image_metadata = &display.metadata["image/png"];
    assert_eq!(image_metadata["width"], logical_width);
    assert_eq!(image_metadata["height"], logical_height);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Rendering an inch-based (Quarto) intrinsic-size plot at its intrinsic size
/// should produce a crisp, high-DPI PNG rather than one at the low base screen
/// DPI. Regression test for posit-dev/positron#15026.
#[test]
fn test_render_intrinsic_size_uses_high_dpi() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    // Create a plot carrying a Quarto intrinsic size of 4x2 inches.
    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(4.0),
            fig_height: Some(2.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });

    let plot_comm_id = recv_plot_comm_open(&frontend);

    // Render at intrinsic size (size = null), as the plot pane does when the
    // intrinsic sizing policy is selected. Use pixel_ratio 1 (a non-HiDPI
    // display) to expose the low-resolution bug.
    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": null, "pixel_ratio": 1.0, "format": "png"
        }),
    );

    let reply: PlotBackendReply = serde_json::from_value(reply).unwrap();
    let PlotBackendReply::RenderReply(result) = reply else {
        panic!("Expected RenderReply, got {reply:?}");
    };
    let (width, height) = png_dimensions(&result.data);

    // 4x2 inches at the intrinsic render DPI (192), independent of the base
    // screen DPI. Before the fix this rendered at 384x192 (4x2 in at 96 DPI).
    assert_eq!((width, height), (768, 384));
}

/// Extract the `/MediaBox` numbers from base64-encoded PDF data.
fn pdf_media_box(base64_data: &str) -> Vec<f64> {
    let bytes = BASE64_STANDARD
        .decode(base64_data)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(base64_data))
        .expect("Failed to decode base64 PDF data");
    let text = String::from_utf8_lossy(&bytes);
    let start = text.find("/MediaBox").expect("PDF has a /MediaBox");
    let rest = &text[start + "/MediaBox".len()..];
    let open = rest.find('[').expect("MediaBox array start");
    let close = rest.find(']').expect("MediaBox array end");
    rest[open + 1..close]
        .split_whitespace()
        .map(|n| n.parse::<f64>().expect("MediaBox number"))
        .collect()
}

/// An inch-sized PDF render produces a page of exactly that size, regardless
/// of the pixel ratio, and reports no pixel settings.
#[test]
fn test_render_pdf_in_inches() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 7.25, "height": 5.5, "unit": "inches" },
            "pixel_ratio": 2.0,
            "format": "pdf",
        }),
    );

    let reply: PlotBackendReply = serde_json::from_value(reply).unwrap();
    let PlotBackendReply::RenderReply(result) = reply else {
        panic!("Expected RenderReply, got {reply:?}");
    };
    assert!(result.settings.is_none());

    // 7.25 x 5.5 in at 72 pt/in
    assert_eq!(pdf_media_box(&result.data), vec![0.0, 0.0, 522.0, 396.0]);
}

/// A pixel-sized render goes through the `RenderSize` pixel arm: the image is
/// scaled by the pixel ratio and the settings report the logical size.
#[test]
fn test_render_png_in_pixels() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 400, "height": 300, "unit": "pixels" },
            "pixel_ratio": 2.0,
            "format": "png",
        }),
    );

    let reply: PlotBackendReply = serde_json::from_value(reply).unwrap();
    let PlotBackendReply::RenderReply(result) = reply else {
        panic!("Expected RenderReply, got {reply:?}");
    };
    assert_eq!(png_dimensions(&result.data), (800, 600));

    let settings = result.settings.expect("pixel renders report settings");
    assert_eq!(
        settings.size,
        Some(PlotSize {
            width: 400,
            height: 300
        })
    );
}

/// Extract the `viewBox` numbers from base64-encoded SVG data. The `viewBox`
/// is in points for both of Ark's SVG devices. Cairo writes it as
/// `viewBox="0 0 522 396"` and svglite as `viewBox='0 0 522.00 396.00'`, and
/// unlike `width` and `height` (which older Cairo writes without a unit) its
/// numbers don't vary with the device's version.
fn svg_view_box(base64_data: &str) -> Vec<f64> {
    let bytes = BASE64_STANDARD
        .decode(base64_data)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(base64_data))
        .expect("Failed to decode base64 SVG data");
    let text = String::from_utf8_lossy(&bytes);
    let start = text.find("viewBox=").expect("SVG has a viewBox");
    let rest = &text[start + "viewBox=".len()..];
    let quote = rest.chars().next().expect("viewBox value");
    let rest = &rest[quote.len_utf8()..];
    let close = rest.find(quote).expect("viewBox value end");
    rest[..close]
        .split_whitespace()
        .map(|n| n.parse::<f64>().expect("viewBox number"))
        .collect()
}

/// An inch-sized SVG render produces a page of exactly that size, regardless
/// of the pixel ratio, and reports no pixel settings.
#[test]
fn test_render_svg_in_inches() {
    // Draws with svglite, a required test package. Cairo's `svg()`, the
    // fallback, needs XQuartz on macOS, so it can't be relied on in CI.
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 7.25, "height": 5.5, "unit": "inches" },
            "pixel_ratio": 2.0,
            "format": "svg",
        }),
    );

    let Ok(PlotBackendReply::RenderReply(result)) =
        serde_json::from_value::<PlotBackendReply>(reply.clone())
    else {
        panic!("Expected RenderReply, got {reply}");
    };
    assert!(result.settings.is_none());

    // 7.25 x 5.5 in at 72 pt/in
    assert_eq!(svg_view_box(&result.data), vec![0.0, 0.0, 522.0, 396.0]);
}

/// Inch sizes are only meaningful for vector formats, so a raster render in
/// inches is answered with an error rather than a plot.
#[test]
fn test_render_inches_rejects_raster() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 7.25, "height": 5.5, "unit": "inches" },
            "pixel_ratio": 1.0,
            "format": "png",
        }),
    );

    let message = reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("Expected an error reply, got {reply:?}"));
    assert!(message.contains("inches"), "Unexpected error: {message}");
}

/// Pixel sizes are whole pixels, so a fractional one is answered with an error
/// rather than rounded, as it was before sizes could carry a unit.
#[test]
fn test_render_pixels_rejects_fractional_size() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 400.5, "height": 300, "unit": "pixels" },
            "pixel_ratio": 1.0,
            "format": "png",
        }),
    );

    let message = reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("Expected an error reply, got {reply:?}"));
    assert!(message.contains("400.5"), "Unexpected error: {message}");
}

/// A plot area too small for the plot's margins replies with the
/// `PlotTooSmall` error code, so the frontend can say so. posit-dev/positron#17441
#[test]
fn test_render_too_small_replies_with_plot_too_small_code() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 20, "height": 20, "unit": "pixels" }, "pixel_ratio": 1.0, "format": "png"
        }),
    );

    assert_eq!(
        reply["error"]["code"],
        JsonRpcErrorCode::PlotTooSmall as i64
    );
}

/// A page in inches too small for the plot's margins also replies with the
/// `PlotTooSmall` error code.
#[test]
fn test_render_too_small_in_inches_replies_with_plot_too_small_code() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 0.5, "height": 0.5, "unit": "inches" }, "pixel_ratio": 1.0, "format": "pdf"
        }),
    );

    assert_eq!(
        reply["error"]["code"],
        JsonRpcErrorCode::PlotTooSmall as i64
    );
}

/// R raises the too-small message in English in every language today. This
/// guards other-language sessions in case R adds a translation.
#[test]
fn test_render_too_small_in_german_session_replies_with_plot_too_small_code() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request(
        "Sys.setenv(LANGUAGE = 'de'); plot(1:10)",
        ExecuteRequestOptions::default(),
    );
    let plot_comm_id = recv_plot_comm_open(&frontend);

    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 20, "height": 20, "unit": "pixels" }, "pixel_ratio": 1.0, "format": "png"
        }),
    );

    assert_eq!(
        reply["error"]["code"],
        JsonRpcErrorCode::PlotTooSmall as i64
    );
}

#[test]
fn test_render_too_large_replies_with_internal_error() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    let plot_comm_id = recv_plot_comm_open(&frontend);

    // Over ragg's 50000px limit: an R error that isn't R's "doesn't fit" signal
    let reply = render_plot(
        &frontend,
        &plot_comm_id,
        serde_json::json!({
            "size": { "width": 60000, "height": 60000, "unit": "pixels" }, "pixel_ratio": 1.0, "format": "png"
        }),
    );

    assert_eq!(
        reply["error"]["code"],
        JsonRpcErrorCode::InternalError as i64
    );
}

/// Wait for the `positron.plot` comm that a plot opens in dynamic mode, and
/// the end of the execute request that drew it. Returns the comm ID.
fn recv_plot_comm_open(frontend: &DummyArkFrontend) -> String {
    let deadline = std::time::Instant::now() + RECV_TIMEOUT;
    let mut plot_comm_id = None;
    let mut got_idle = false;
    while plot_comm_id.is_none() || !got_idle {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let Some(msg) = frontend.recv_iopub_with_timeout(remaining) else {
            panic!(
                "Timed out waiting for plot comm (plot_comm_id={plot_comm_id:?}, got_idle={got_idle})"
            );
        };
        match msg {
            Message::CommOpen(data) if data.content.target_name == "positron.plot" => {
                plot_comm_id = Some(data.content.comm_id);
            },
            Message::Status(data) if data.content.execution_state == ExecutionState::Idle => {
                got_idle = true;
            },
            _ => {},
        }
    }
    frontend.recv_shell_execute_reply();
    let Some(plot_comm_id) = plot_comm_id else {
        panic!("No plot comm");
    };
    plot_comm_id
}

/// Send a `render` request to a plot comm and return the raw JSON-RPC reply.
fn render_plot(
    frontend: &DummyArkFrontend,
    plot_comm_id: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let data = serde_json::json!({ "method": "render", "params": params, "id": "render-rpc" });
    frontend.send_shell_comm_msg(plot_comm_id.to_string(), data);

    let deadline = std::time::Instant::now() + RECV_TIMEOUT;
    let reply = loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let Some(msg) = frontend.recv_iopub_with_timeout(remaining) else {
            panic!("Timed out waiting for render reply");
        };
        if let Message::CommMsg(msg) = msg {
            if msg.content.comm_id == plot_comm_id {
                break msg.content.data;
            }
        }
    };
    frontend.recv_iopub_idle();
    reply
}

/// Test that plots in inline output (output_width_px set, but no fig
/// dimensions) render at the Quarto default figure size rather than growing
/// with the output width (posit-dev/positron#15260).
#[test]
fn test_plot_with_output_width_uses_default_fig_size() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 7 inches * DPI, 5 inches * DPI
    assert_eq!(width, (7.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (5.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that the default figure size in inline output is rendered at the
/// output pixel ratio and reports its logical size in the metadata.
#[test]
fn test_plot_with_output_width_and_pixel_ratio_uses_default_fig_size() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            output_width_px: Some(600.0),
            output_pixel_ratio: Some(2.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    let logical_width = (7.0 * DEFAULT_DPI).round() as u32;
    let logical_height = (5.0 * DEFAULT_DPI).round() as u32;

    assert_eq!(width, logical_width * 2);
    assert_eq!(height, logical_height * 2);

    let image_metadata = &display.metadata["image/png"];
    assert_eq!(image_metadata["width"], logical_width);
    assert_eq!(image_metadata["height"], logical_height);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that the `ark.plot.width` option overrides the default figure size
/// used in inline output.
#[test]
fn test_plot_option_overrides_output_width_default() {
    let frontend = DummyArkFrontend::lock();

    frontend.execute_request_invisibly("options(ark.plot.width = 4)");

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 4 inches (option) * DPI, 5 inches (default) * DPI
    assert_eq!(width, (4.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (5.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that the `ark.plot.height` option overrides the default figure height
/// used in inline output, with the width keeping its default.
#[test]
fn test_plot_height_option_overrides_output_width_default() {
    let frontend = DummyArkFrontend::lock();

    frontend.execute_request_invisibly("options(ark.plot.height = 3)");

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 7 inches (default) * DPI, 3 inches (option) * DPI
    assert_eq!(width, (7.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (3.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that a cell's fig-width/fig-height win over the session-wide
/// `ark.plot.width`/`ark.plot.height` options (posit-dev/positron#15287).
#[test]
fn test_plot_fig_size_metadata_overrides_plot_options() {
    let frontend = DummyArkFrontend::lock();

    frontend.execute_request_invisibly("options(ark.plot.width = 10, ark.plot.height = 8)");

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(2.0),
            fig_height: Some(2.0),
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 2 inches * DPI on both sides, ignoring the options
    assert_eq!(width, (2.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (2.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that a lone fig-width wins over `ark.plot.width`, while the height
/// comes from `ark.plot.height` rather than the Quarto default
/// (posit-dev/positron#15287).
#[test]
fn test_plot_lone_fig_width_metadata_with_plot_options() {
    let frontend = DummyArkFrontend::lock();

    frontend.execute_request_invisibly("options(ark.plot.width = 10, ark.plot.height = 3)");

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions {
        positron: Some(ExecuteRequestPositron {
            fig_width: Some(2.0),
            output_width_px: Some(600.0),
            ..Default::default()
        }),
        ..ExecuteRequestOptions::default()
    });
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    // 2 inches (cell) * DPI, 3 inches (option) * DPI
    assert_eq!(width, (2.0 * DEFAULT_DPI).round() as u32);
    assert_eq!(height, (3.0 * DEFAULT_DPI).round() as u32);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that plots without sizing metadata render at the default 800x600.
#[test]
fn test_plot_default_size_without_metadata() {
    let frontend = DummyArkFrontend::lock();

    let code = "plot(1:10)";
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let display = frontend.recv_iopub_display_data_content();
    let png_data = display.data["image/png"]
        .as_str()
        .expect("display_data should contain image/png");
    let (width, height) = png_dimensions(png_data);

    assert_eq!(width, 800);
    assert_eq!(height, 600);

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that a plot created during a `frontend_ready` comm handler works.
///
/// Previously this deadlocked because Shell blocked on the comm_msg while
/// the R thread blocked on the barrier in `CommEvent::Opened`. Now Shell
/// drains comm events while waiting for the handler to complete.
///
/// The UI comm remains visible during its own dispatch (via nested
/// `RefCell` on the handler), so the plot goes through the Positron
/// `comm_open` path as usual.
#[test]
fn test_plot_during_frontend_ready() {
    let frontend = DummyArkFrontend::lock();
    let comm_id = frontend.open_ui_comm();

    // Register a session_init hook that creates a plot.
    frontend.send_execute_request(
        "setHook('positron.session_init', function(start_type) plot(1:10))",
        ExecuteRequestOptions::default(),
    );
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Trigger the hook via frontend_ready (an event, not an RPC — no `id` field).
    let data = serde_json::json!({
        "method": "frontend_ready",
        "params": { "start_type": "new" },
    });
    frontend.send_shell_comm_msg(String::from(&comm_id), data);
    frontend.recv_iopub_busy();

    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    frontend.recv_iopub_idle();
}

/// Test that a plot created without an active execution context (e.g. from
/// a task callback that fires between execute requests) has empty metadata.
///
/// This exercises the `capture_execution_context` fallback path where no
/// context was pushed via `graphics_on_execute_request`.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "Requires debug-only test routines")]
fn test_plot_without_execution_context_has_empty_metadata() {
    let frontend = DummyArkFrontend::lock();

    // Spawn an idle task that creates a plot. Idle tasks run during the
    // event loop between execute requests, so no execution context is
    // active when the plot is produced.
    frontend.send_execute_request(
        r#"invisible(.Call("ps_test_spawn_eval_idle_task", "plot(1:10)"))"#,
        ExecuteRequestOptions::default(),
    );
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // After the request completes, R re-enters the idle loop. The test
    // thread is blocked here (not sending new requests), so `select`
    // picks up the idle task and the display_data arrives promptly.
    let display_id = frontend.recv_iopub_display_data_id();

    // Query metadata using the display_id from the plot
    let query_code = format!(".ps.graphics.get_metadata('{display_id}')");
    frontend.send_execute_request(&query_code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let result = frontend.recv_iopub_execute_result();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // execution_id and code should be empty since the plot was created
    // outside of any execute request
    assert!(result.contains("$execution_id\n[1] \"\""));
    assert!(result.contains("$code\n[1] \"\""));
}

/// Test that `dev.hold()` suppresses intermediate plot output.
///
/// Without hold, each `plot()` call emits a separate `display_data`.
/// With hold active, intermediate plots are suppressed and only the
/// final state after `dev.flush()` is emitted.
#[test]
fn test_dev_hold_suppresses_intermediate_plots() {
    let frontend = DummyArkFrontend::lock();

    // Hold, draw two intermediate plots, then flush.
    // Only the final plot should produce output.
    let code = r#"
invisible(dev.hold())
plot(1:5)
plot(1:3)
invisible(dev.flush())
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Test that `dev.hold()` persists across execute requests.
///
/// A hold started in one request should suppress output until
/// `dev.flush()` is called in a subsequent request.
#[test]
fn test_dev_hold_across_execute_requests() {
    let frontend = DummyArkFrontend::lock();

    // Hold and plot without flushing. No display_data should appear.
    frontend.send_execute_request(
        "invisible(dev.hold())\nplot(1:5)",
        ExecuteRequestOptions::default(),
    );
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Flush in a separate request. The held plot should now appear.
    frontend.send_execute_request("invisible(dev.flush())", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_display_data();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

// Positron-path plot tests (dynamic plots via comm channels)
//
// These tests connect the UI comm to enable the Positron plot path
// (comm-based dynamic plots) instead of the Jupyter protocol path
// (display_data / update_display_data).
//
// In the Positron path:
// - New plots open a "positron.plot" comm (via CommEvent::Opened through
//   Shell, arriving on IOPub after idle).
// - Plot updates send a comm_msg directly on IOPub (arriving before idle).
//
// Regression tests for https://github.com/posit-dev/ark/pull/1100

/// Positron path: a single plot opens a plot comm.
#[test]
fn test_positron_simple_plot() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: two plots in a single request each open their own comm.
#[test]
fn test_positron_multiple_plots() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    frontend.send_execute_request("plot(1:10)\nplot(2:20)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let open1 = frontend.recv_iopub_comm_open();
    let open2 = frontend.recv_iopub_comm_open();
    assert_eq!(open1.target_name, "positron.plot");
    assert_eq!(open2.target_name, "positron.plot");
    assert_ne!(open1.comm_id, open2.comm_id);
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `par(mfrow)` creates one plot comm with panel updates.
///
/// The first panel opens a plot comm; the second panel sends an update
/// on the same comm. Plot ID stays the same (no new page).
#[test]
fn test_positron_par_multi_panel() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
par(mfrow = c(2, 1))
plot(1:10)
id1 <- .ps.internal(current_plot_id())
plot(2:20)
id2 <- .ps.internal(current_plot_id())
stopifnot(id1 == id2)
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    // Panel update arrives after comm_open (barrier ensures ordering)
    let update = frontend.recv_iopub_comm_msg();
    assert_eq!(update.comm_id, open.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: layers drawn on a page just before the next page starts
/// reach that page's comm as an update.
///
/// `plot.default()` holds the device while it calls `plot.new()`, so the red
/// point on page 1 is recorded while rendering is held. Its update must still
/// be sent on page 1's comm after the hold is released
/// (posit-dev/positron#17240).
#[test]
fn test_positron_held_layers_update_previous_page() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    plot(1:10)
    points(5, 5, col = "red")
    plot(1:5)
    points(3, 3, col = "blue")
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open1 = frontend.recv_iopub_comm_open();
    let open2 = frontend.recv_iopub_comm_open();
    assert_ne!(open1.comm_id, open2.comm_id);

    // Page 1 gets its held update once `plot.default()` releases the hold,
    // with a fresh rendering of the finished page
    let update1 = frontend.recv_iopub_comm_msg();
    assert_eq!(update1.comm_id, open1.comm_id);
    assert_eq!(update1.data["method"], "update");
    assert!(update1.data["params"]["pre_render"]["data"].is_string());

    // Page 2 gets its update when the request completes
    let update2 = frontend.recv_iopub_comm_msg();
    assert_eq!(update2.comm_id, open2.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: a page is complete in the frontend while R waits at the
/// `devAskNewPage()` prompt.
///
/// `demo(graphics)` sets `devAskNewPage(TRUE)`, so R asks "Hit <Return> to
/// see next plot" inside `plot.new()`, after `plot.default()` has held the
/// device. The red point on page 1 was drawn before that hold, so it must
/// reach the frontend before the prompt (posit-dev/positron#7680).
#[test]
fn test_positron_ask_new_page_prompt_shows_complete_page() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    old <- grDevices::devAskNewPage(TRUE)
    on.exit(grDevices::devAskNewPage(old))
    plot(1:10)
    points(5, 5, col = "red")
    plot(1:5)
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // R also asks before the first page on a fresh device
    assert_eq!(
        frontend.recv_stdin_input_request(),
        "Hit <Return> to see next plot: "
    );
    frontend.send_stdin_input_reply(String::new());

    let open1 = frontend.recv_iopub_comm_open();

    assert_eq!(
        frontend.recv_stdin_input_request(),
        "Hit <Return> to see next plot: "
    );

    // R can't continue until we reply, so this update was sent before the prompt
    let update1 = frontend.recv_iopub_comm_msg();
    assert_eq!(update1.comm_id, open1.comm_id);
    assert_eq!(update1.data["method"], "update");

    frontend.send_stdin_input_reply(String::new());

    // Page 1 was complete at the prompt, so it gets no second update
    let open2 = frontend.recv_iopub_comm_open();
    assert_ne!(open1.comm_id, open2.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: layers added to a page reach the frontend before
/// `readline()` waits for the user (posit-dev/positron#7680).
#[test]
fn test_positron_readline_shows_complete_page() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    plot(1:10)
    points(5, 5, col = "red")
    invisible(readline("Continue? "))
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open = frontend.recv_iopub_comm_open();

    assert_eq!(frontend.recv_stdin_input_request(), "Continue? ");

    // R can't continue until we reply, so this update was sent before the prompt
    let update = frontend.recv_iopub_comm_msg();
    assert_eq!(update.comm_id, open.comm_id);
    assert_eq!(update.data["method"], "update");

    frontend.send_stdin_input_reply(String::new());

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: drawing done while held, after the update sent at an input
/// prompt, still reaches the frontend when the hold is released.
///
/// Page 1 has two panels. The red point is drawn before `dev.hold()`, so it
/// is sent at the prompt. Panel 2 is drawn while held, so it must arrive as
/// a later update for the same page at `dev.flush()`.
#[test]
fn test_positron_readline_while_held_keeps_later_panel() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    old <- par(mfrow = c(1, 2))
    on.exit(par(old))
    plot(1:10)
    points(5, 5, col = "red")
    invisible(dev.hold())
    plot(1:5)
    invisible(readline("Continue? "))
    invisible(dev.flush())
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open = frontend.recv_iopub_comm_open();

    assert_eq!(frontend.recv_stdin_input_request(), "Continue? ");

    // The red point, drawn before the hold, is sent before the prompt
    let at_prompt = frontend.recv_iopub_comm_msg();
    assert_eq!(at_prompt.comm_id, open.comm_id);
    assert_eq!(at_prompt.data["method"], "update");

    frontend.send_stdin_input_reply(String::new());

    // Panel 2 is sent when `dev.flush()` releases the hold
    let at_flush = frontend.recv_iopub_comm_msg();
    assert_eq!(at_flush.comm_id, open.comm_id);
    assert_eq!(at_flush.data["method"], "update");
    assert_ne!(
        at_flush.data["params"]["pre_render"]["data"],
        at_prompt.data["params"]["pre_render"]["data"]
    );

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: a page sent at an input prompt while held isn't sent again
/// at `dev.flush()` when nothing was drawn under the hold.
#[test]
fn test_positron_readline_while_held_no_redundant_update() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    plot(1:10)
    points(5, 5, col = "red")
    invisible(dev.hold())
    invisible(readline("Continue? "))
    invisible(dev.flush())
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open = frontend.recv_iopub_comm_open();

    assert_eq!(frontend.recv_stdin_input_request(), "Continue? ");

    let update = frontend.recv_iopub_comm_msg();
    assert_eq!(update.comm_id, open.comm_id);
    assert_eq!(update.data["method"], "update");

    frontend.send_stdin_input_reply(String::new());

    // No second update for the page at `dev.flush()`
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `dev.hold()` keeps hiding a page drawn entirely while held,
/// even when R waits for input before `dev.flush()`.
#[test]
fn test_positron_readline_keeps_held_page_hidden() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
local({
    invisible(dev.hold())
    plot(1:10)
    invisible(readline("Continue? "))
    invisible(dev.flush())
})
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    assert_eq!(frontend.recv_stdin_input_request(), "Continue? ");
    frontend.send_stdin_input_reply(String::new());

    // The page is only sent once the hold is released
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `layout()` + multi-plot works like `par(mfrow)`.
///
/// Same as `test_positron_par_multi_panel` but with `layout()` inside a
/// function call, which exercises a slightly different R code path.
///
/// Regression: https://github.com/posit-dev/ark/pull/1100#discussion_r2942816670
#[test]
fn test_positron_layout_multi_plot() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
plt2 = function() {
  layout(matrix(1:2, 2))
  plot(1, 1)
  id1 <- .ps.internal(current_plot_id())
  plot(1, 1)
  id2 <- .ps.internal(current_plot_id())
  stopifnot(id1 == id2)
}
plt2()
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    // Second panel update arrives after comm_open (barrier ensures ordering)
    let update = frontend.recv_iopub_comm_msg();
    assert_eq!(update.comm_id, open.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `dev.hold()` suppresses intermediate plot output.
///
/// Only the final state after `dev.flush()` produces a plot comm.
#[test]
fn test_positron_dev_hold_suppresses() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
invisible(dev.hold())
plot(1:5)
plot(1:3)
invisible(dev.flush())
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    // Only one plot comm for the final state
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `dev.hold()` persists across execute requests.
///
/// A hold started in one request should suppress output until
/// `dev.flush()` is called in a subsequent request.
#[test]
fn test_positron_dev_hold_across_requests() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    // Hold and plot without flushing. No plot comm should open.
    frontend.send_execute_request(
        "invisible(dev.hold())\nplot(1:5)",
        ExecuteRequestOptions::default(),
    );
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Flush in a separate request. The held plot should now appear.
    frontend.send_execute_request("invisible(dev.flush())", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: three separate requests each produce a plot comm.
///
/// Simulates running different packages (e.g. rpart, sf, rpart) one at a
/// time, each producing their own plot.
///
/// Regression: https://github.com/posit-dev/ark/pull/1100#discussion_r2942842898
#[test]
fn test_positron_sequential_plots() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    for i in 1..=3 {
        let code = format!("plot({i}:10)");
        frontend.send_execute_request(&code, ExecuteRequestOptions::default());
        frontend.recv_iopub_busy();
        frontend.recv_iopub_execute_input();
        let open = frontend.recv_iopub_comm_open();
        assert_eq!(open.target_name, "positron.plot");
        frontend.recv_iopub_ui_prompt_state();
        frontend.recv_iopub_idle();
        frontend.recv_shell_execute_reply();
    }
}

/// Positron path: switching to `png()` and back preserves our plot.
///
/// The png device is separate from the positron device and should not
/// produce plot comms.
#[test]
fn test_positron_graphics_device_swap() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
plot(1:10)
grDevices::png(tempfile(fileext = ".png"))
plot(1:20)
invisible(dev.off())
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    // Only one plot comm for the first plot (on our device)
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: plotting in a loop produces one comm per iteration.
#[test]
fn test_positron_loop_plots() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
for (i in 1:3) {
  plot(i)
}
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let open1 = frontend.recv_iopub_comm_open();
    let open2 = frontend.recv_iopub_comm_open();
    let open3 = frontend.recv_iopub_comm_open();
    assert_eq!(open1.target_name, "positron.plot");
    assert_eq!(open2.target_name, "positron.plot");
    assert_eq!(open3.target_name, "positron.plot");
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `par(mfrow)` with 4 plots in a 3-panel layout.
///
/// The first 3 plots fill the layout (1 new + 2 updates on the same comm).
/// The 4th plot overflows to a new page, opening a second comm.
#[test]
fn test_positron_par_overflow_to_new_page() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
par(mfrow = c(3, 1))
plot(1:3)
plot(4:6)
plot(7:9)
plot(10:12)
par(mfrow = c(1, 1))
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // First page comm (barrier ensures comm_open arrives before updates)
    let open1 = frontend.recv_iopub_comm_open();
    assert_eq!(open1.target_name, "positron.plot");

    // Panels 2 and 3 update the first page
    let update1 = frontend.recv_iopub_comm_msg();
    let update2 = frontend.recv_iopub_comm_msg();
    assert_eq!(update1.comm_id, open1.comm_id);
    assert_eq!(update2.comm_id, open1.comm_id);

    // Second page comm (4th plot overflows to a new page)
    let open2 = frontend.recv_iopub_comm_open();
    assert_eq!(open2.target_name, "positron.plot");
    assert_ne!(open1.comm_id, open2.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `dev.hold()` / `dev.flush()` run one line at a time.
///
/// Each line is a separate execute request, simulating interactive use.
#[test]
fn test_positron_dev_hold_flush_interactive() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    // Hold
    frontend.send_execute_request("invisible(dev.hold())", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Draw first plot (held, no comm should open)
    frontend.send_execute_request("plot(1:10)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Draw over it (still held)
    frontend.send_execute_request("abline(1, 2)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();

    // Flush - the combined plot should now appear
    frontend.send_execute_request("invisible(dev.flush())", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();
    let open = frontend.recv_iopub_comm_open();
    assert_eq!(open.target_name, "positron.plot");
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `comm_open` arrives while R is still executing.
///
/// Uses `readline()` as a synchronisation barrier: R blocks on stdin after
/// plotting, so receiving `comm_open` before the input request proves the
/// comm was published mid-execution (not deferred to the cleanup phase).
#[test]
fn test_positron_plot_comm_open_during_execution() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let options = ExecuteRequestOptions {
        allow_stdin: true,
        ..Default::default()
    };

    let code = r#"
for (i in 1:3) plot(i)
readline("sync>")
"#;
    frontend.send_execute_request(code, options);
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // All 3 comm_opens arrive while R is still executing (before readline)
    let open1 = frontend.recv_iopub_comm_open();
    let open2 = frontend.recv_iopub_comm_open();
    let open3 = frontend.recv_iopub_comm_open();
    assert_eq!(open1.target_name, "positron.plot");
    assert_eq!(open2.target_name, "positron.plot");
    assert_eq!(open3.target_name, "positron.plot");

    // R is blocked on readline(), proving the comms arrived mid-execution
    let prompt = frontend.recv_stdin_input_request();
    assert_eq!(prompt, "sync>");

    // Unblock R
    frontend.send_stdin_input_reply(String::from(""));

    // readline() return value
    frontend.recv_iopub_execute_result();
    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

/// Positron path: `layout()` panels share the same plot ID, overflow gets a new one.
///
/// Verifies that the second `plot()` call within a 2-panel layout doesn't
/// trigger a new page (plot ID stays the same), while a third `plot()` that
/// overflows the layout creates a new page (new plot ID).
#[test]
fn test_positron_layout_plot_id_stability() {
    let frontend = DummyArkFrontend::lock();
    frontend.open_ui_comm();

    let code = r#"
layout(matrix(1:2, 2))
plot(1, 1)
id1 <- .ps.internal(current_plot_id())
plot(1, 1)
id2 <- .ps.internal(current_plot_id())
plot(1, 1)
id3 <- .ps.internal(current_plot_id())
stopifnot(
    id1 == id2,
    id2 != id3
)
"#;
    frontend.send_execute_request(code, ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    // First panel opens a plot comm
    let open1 = frontend.recv_iopub_comm_open();
    assert_eq!(open1.target_name, "positron.plot");

    // Second panel updates the same comm (no new page)
    let update = frontend.recv_iopub_comm_msg();
    assert_eq!(update.comm_id, open1.comm_id);

    // Third plot overflows to a new page
    let open2 = frontend.recv_iopub_comm_open();
    assert_eq!(open2.target_name, "positron.plot");
    assert_ne!(open1.comm_id, open2.comm_id);

    frontend.recv_iopub_ui_prompt_state();
    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
}

// Shadow device size follows the Plots pane (posit-dev/positron#12138)

const DPI: &str = ".ps.internal(default_resolution_in_pixels_per_inch())";

#[test]
fn test_render_settings_before_device_creation() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    frontend.send_plot_render_settings(&ui_comm_id, 800, 600);

    let code = format!(
        "x <- .ark.graphics.device(); isTRUE(all.equal(dev.size('in'), c(800, 600) / {DPI}))"
    );
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_render_settings_after_device_creation() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    frontend.execute_request_with_ui_comm("x <- .ark.graphics.device(); 'ok'", |result| {
        assert_eq!(result, "[1] \"ok\"")
    });
    frontend.send_plot_render_settings(&ui_comm_id, 1000, 500);

    let code = format!("isTRUE(all.equal(dev.size('in'), c(1000, 500) / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));

    // grid reads the device size through the device's `size` callback.
    // `grid.newpage()` opens a plot comm, so collect the messages instead.
    frontend.execute_request_collect(
        "grid::grid.newpage(); w <- grid::convertWidth(grid::unit(1, 'npc'), 'in', valueOnly = TRUE)",
    );
    let code = format!("isTRUE(all.equal(w, 1000 / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_resize_targets_ark_device_not_current_device() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    frontend.execute_request_with_ui_comm(
        "x <- .ark.graphics.device(); ark_dev <- dev.cur(); f <- tempfile(fileext = '.pdf'); pdf(f, width = 3, height = 2); 'ok'",
        |result| assert_eq!(result, "[1] \"ok\""),
    );
    frontend.send_plot_render_settings(&ui_comm_id, 800, 600);

    // The pdf device is untouched and still current
    frontend.execute_request_with_ui_comm("isTRUE(all.equal(dev.size('in'), c(3, 2)))", |result| {
        assert_eq!(result, "[1] TRUE")
    });

    let code = format!(
        "invisible(dev.off()); invisible(dev.set(ark_dev)); isTRUE(all.equal(dev.size('in'), c(800, 600) / {DPI}))"
    );
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_resize_after_ark_device_closed() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    frontend.execute_request_with_ui_comm(
        "x <- .ark.graphics.device(); invisible(dev.off()); 'ok'",
        |result| assert_eq!(result, "[1] \"ok\""),
    );
    frontend.send_plot_render_settings(&ui_comm_id, 700, 350);

    let code = format!(
        "x <- .ark.graphics.device(); isTRUE(all.equal(dev.size('in'), c(700, 350) / {DPI}))"
    );
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_resize_with_png_fallback_device() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    frontend.execute_request_with_ui_comm(
        "options(ark.ragg = FALSE); .ps.internal(use_ragg())",
        |result| assert_eq!(result, "[1] FALSE"),
    );
    frontend.execute_request_with_ui_comm("x <- .ark.graphics.device(); 'ok'", |result| {
        assert_eq!(result, "[1] \"ok\"")
    });
    frontend.send_plot_render_settings(&ui_comm_id, 1000, 500);

    let code = format!("isTRUE(all.equal(dev.size('in'), c(1000, 500) / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_no_ui_comm_keeps_default_device_size() {
    let frontend = DummyArkFrontend::lock();
    frontend.execute_request(
        "x <- .ark.graphics.device(); isTRUE(all.equal(dev.size('px'), c(480, 480)))",
        |result| assert_eq!(result, "[1] TRUE"),
    );
}

#[test]
fn test_legend_measured_at_pane_size() {
    // posit-dev/positron#13500
    let frontend = DummyArkFrontend::lock();

    if !frontend.is_installed("ragg") {
        report_skipped("test_legend_measured_at_pane_size", "ragg");
        return;
    }

    let ui_comm_id = frontend.open_ui_comm();
    frontend.send_plot_render_settings(&ui_comm_id, 792, 714);

    frontend.execute_request_collect(
        "plot(1:10); w_ark <- legend('topright', legend = c('Adelie', 'Chinstrap', 'Gentoo'), pch = 1, title = 'Species')$rect$w",
    );

    // Same plot on a ragg device opened directly at the pane size
    let code = format!(
        "f <- tempfile(fileext = '.png'); ragg::agg_png(f, width = 792, height = 714, res = {DPI}); plot(1:10); w_ref <- legend('topright', legend = c('Adelie', 'Chinstrap', 'Gentoo'), pch = 1, title = 'Species')$rect$w; invisible(dev.off()); isTRUE(all.equal(w_ark, w_ref))"
    );
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

// A replayed display list can run R code (`recordGraphics()`). That code must
// not open a nested prompt while the UI comm handler is running.
#[test]
fn test_resize_replay_does_not_enter_browser() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();

    // Draws nothing the first time, calls `browser()` and `readline()` on
    // replay. `after_browser` is set only if the replay continues after the
    // nested prompt closes.
    frontend.execute_request_collect(
        "first <- TRUE; after_browser <- FALSE; plot.new(); recordGraphics({ if (!first) { browser(); readline('x? '); after_browser <<- TRUE }; first <<- FALSE }, list(), environment())",
    );

    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    // A nested REPL would still hold the UI comm handler borrow, so this
    // second message would panic with a `BorrowMutError`
    frontend.send_plot_render_settings(&ui_comm_id, 950, 450);

    frontend.execute_request_with_ui_comm("after_browser", |result| assert_eq!(result, "[1] TRUE"));

    frontend.execute_request_with_ui_comm("1 + 1", |result| assert_eq!(result, "[1] 2"));
}

/// Comm IDs of the `positron.plot` comms opened in `messages`
fn plot_comm_opens(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|msg| match msg {
            Message::CommOpen(data) if data.content.target_name == "positron.plot" => {
                Some(data.content.comm_id.clone())
            },
            _ => None,
        })
        .collect()
}

/// Number of comm messages sent on `comm_id` in `messages`
fn comm_msg_count(messages: &[Message], comm_id: &str) -> usize {
    messages
        .iter()
        .filter(|msg| matches!(msg, Message::CommMsg(data) if data.content.comm_id == comm_id))
        .count()
}

/// Draw a plot and return the ID of the plot comm it opens
#[track_caller]
fn draw_plot(frontend: &DummyArkFrontend, code: &str) -> String {
    let opens = plot_comm_opens(&frontend.execute_request_collect(code));
    assert_eq!(opens.len(), 1);
    opens.into_iter().next().unwrap_or_default()
}

/// Draws a plot whose replay throws an R error. The first draw succeeds.
const PLOT_FAILING_ON_REPLAY: &str = "first <- TRUE; plot(1:10); recordGraphics({ if (!first) stop('replay boom'); first <<- FALSE }, list(), environment())";

#[test]
fn test_resize_with_existing_plot_updates_par_without_plot_events() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    let plot_comm_id = draw_plot(&frontend, "plot(1:10)");

    // Panics if the resize opens or updates a plot comm
    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    let code = format!("isTRUE(all.equal(par('din'), c(900, 450) / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));

    // Adding to the plot updates the same plot
    let messages = frontend.execute_request_collect("abline(h = 5)");
    assert_eq!(plot_comm_opens(&messages).len(), 0);
    assert_eq!(comm_msg_count(&messages, &plot_comm_id), 1);
}

#[test]
fn test_resize_replay_error_is_contained() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    draw_plot(&frontend, PLOT_FAILING_ON_REPLAY);

    // Panics on stream output (error or warning text)
    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    // A new plot opens a new comm, so the plot hooks are active again. Panics
    // on stream output, so no deferred warning is printed either.
    draw_plot(&frontend, "plot(1:10)");
}

#[test]
fn test_resize_replay_keeps_other_device_current() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    draw_plot(&frontend, "plot(1:10)");

    frontend.execute_request_with_ui_comm(
        "ark_dev <- dev.cur(); f <- tempfile(fileext = '.pdf'); pdf(f, width = 3, height = 2, compress = FALSE); pdf_dev <- dev.cur(); 'ok'",
        |result| assert_eq!(result, "[1] \"ok\""),
    );

    // Panics if the resize opens or updates a plot comm
    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    frontend.execute_request_with_ui_comm(
        "identical(dev.cur(), pdf_dev) && isTRUE(all.equal(dev.size('in'), c(3, 2)))",
        |result| assert_eq!(result, "[1] TRUE"),
    );

    // The replay drew no page on the pdf device
    frontend.execute_request_with_ui_comm(
        "invisible(dev.off()); sum(grepl('/Type /Page /', readLines(f, warn = FALSE), fixed = TRUE, useBytes = TRUE))",
        |result| assert_eq!(result, "[1] 0"),
    );

    let code =
        format!("invisible(dev.set(ark_dev)); isTRUE(all.equal(par('din'), c(900, 450) / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}

#[test]
fn test_resize_during_dev_hold() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();

    // The hold defers the plot
    let messages = frontend.execute_request_collect("invisible(dev.hold()); plot(1:10)");
    assert_eq!(plot_comm_opens(&messages).len(), 0);

    // Panics if the resize opens or updates a plot comm
    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    let messages = frontend.execute_request_collect("invisible(dev.flush())");
    assert_eq!(plot_comm_opens(&messages).len(), 1);
}

#[test]
fn test_resize_replay_error_restores_current_device() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    draw_plot(&frontend, PLOT_FAILING_ON_REPLAY);

    frontend.execute_request_with_ui_comm(
        "f <- tempfile(fileext = '.pdf'); pdf(f, width = 3, height = 2); pdf_dev <- dev.cur(); 'ok'",
        |result| assert_eq!(result, "[1] \"ok\""),
    );

    // Panics on stream output
    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    frontend.execute_request_with_ui_comm(
        "identical(dev.cur(), pdf_dev) && isTRUE(all.equal(dev.size('in'), c(3, 2)))",
        |result| assert_eq!(result, "[1] TRUE"),
    );
}

#[test]
fn test_resize_at_nested_prompt_skips_replay() {
    let frontend = DummyArkFrontend::lock();
    let ui_comm_id = frontend.open_ui_comm();
    draw_plot(&frontend, "plot(1:10)");
    frontend.execute_request_with_ui_comm("din_before <- par('din'); 'ok'", |result| {
        assert_eq!(result, "[1] \"ok\"")
    });

    // Stop at a browser prompt inside a function
    frontend.execute_request_collect("f <- function() browser(); f()");

    frontend.send_plot_render_settings(&ui_comm_id, 900, 450);

    // No replay at a nested prompt, so base graphics state is unchanged, but
    // the device bounds follow the pane
    // (At a browser prompt, results arrive on stdout)
    let stdout = frontend.execute_request_with_ui_comm_stdout("identical(par('din'), din_before)");
    assert_eq!(stdout, "[1] TRUE\n");
    let code = format!("isTRUE(all.equal(dev.size('in'), c(900, 450) / {DPI}))");
    let stdout = frontend.execute_request_with_ui_comm_stdout(&code);
    assert_eq!(stdout, "[1] TRUE\n");

    frontend.execute_request_collect("Q");

    // The next plot uses the new size
    draw_plot(&frontend, "plot(1:10)");
    let code = format!("isTRUE(all.equal(par('din'), c(900, 450) / {DPI}))");
    frontend.execute_request_with_ui_comm(&code, |result| assert_eq!(result, "[1] TRUE"));
}
