#
# graphics.R
#
# Copyright (C) 2022-2025 by Posit Software, PBC
#
#

# The Ark graphics device name
ARK_GRAPHICS_DEVICE_NAME <- ".ark.graphics.device"

# Set up "before plot new" hooks. This is our cue for
# saving up the state of a plot before it gets wiped out.
setHook("before.plot.new", action = "replace", function(...) {
    .ps.Call("ps_graphics_before_plot_new", "before.plot.new")
})
setHook("before.grid.newpage", action = "replace", function(...) {
    .ps.Call("ps_graphics_before_plot_new", "before.grid.newpage")
})

#' Ark's graphics device creation entry point
#'
#' It is critical that this function:
#' - Be findable by `get0(".ark.graphics.device", globalenv(), inherits = TRUE)`
#' - Match the name of `ARK_GRAPHICS_DEVICE_NAME`
#' - Match the name we set in `options(device = ARK_GRAPHICS_DEVICE_NAME)`
#'
#' That teaches `dev.new()` and `GECurrentDevice()` (used by grid, among other
#' things) how to create a new Ark graphics device when the first plot opens.
#'
#' `options(device =)` also takes a function, but in a fresh session if
#' `grDevices::dev.interactive(orNone = TRUE)` is called when the device is
#' `"null device"` and `getOption("device")` returns a function, then it can't
#' determine if the device that function would create is interactive or not, and
#' we incorrectly look non-interactive, so we don't use that feature, and
#' neither does RStudio (posit-dev/positron#7681).
#'
#' @export
.ark.graphics.device <- function() {
    .ps.Call("ps_graphics_device")
}

#' @export
.ps.graphics.create_device <- function() {
    # Create the graphics device that we are going to shadow.
    # Creating a graphics device mutates global state, we don't need to capture
    # the return value.
    device_shadow()

    # Update the device name + description in the base environment.
    index <- grDevices::dev.cur()
    old_device <- .Devices[[index]]
    new_device <- ARK_GRAPHICS_DEVICE_NAME

    # Copy device attributes. Usually, this is just the file path.
    attributes(new_device) <- attributes(old_device)

    # Update the devices list.
    .Devices[[index]] <- new_device

    # Replace bindings.
    env_bind_force(baseenv(), ".Devices", .Devices)
    env_bind_force(baseenv(), ".Device", new_device)

    # Now return back to Rust to modify the wrapped callbacks directly
}

#' Replay the Ark device's display list after a Plots pane resize
#'
#' The replay makes base graphics recompute its state (such as `par("din")`)
#' for the new device size. Ark runs this at an idle prompt, not because the
#' user ran something, so all output, messages, and warnings are discarded.
#' This includes `GEplayDisplayList()`'s own "display list redraw incomplete"
#' warning, which R would otherwise print after the user's next command.
#'
#' @export
.ps.graphics.replay_quietly <- function() {
    # `GEplayDisplayList()` restores the current device only when the replay
    # finishes. On an R error it leaves the Ark device current, so restore the
    # previous device here on every exit path.
    old_device <- grDevices::dev.cur()
    on.exit(
        if (old_device %in% grDevices::dev.list()) {
            invisible(grDevices::dev.set(old_device))
        },
        add = TRUE
    )

    utils::capture.output(
        suppressMessages(suppressWarnings(
            .ps.Call("ps_graphics_play_display_list")
        ))
    )
    invisible(NULL)
}

#' @export
.ps.graphics.register_as_interactive <- function() {
    # Set ourselves as a known interactive device.
    # Used by `dev.interactive()`, which is used in `stats:::plot.lm()`
    # to determine if `devAskNewPage(TRUE)` should be set to prompt before
    # each new plot is drawn. We set this on startup rather than on creation
    # of the first graphics device because that is sometimes too late
    # (posit-dev/positron#7681).
    grDevices::deviceIsInteractive(ARK_GRAPHICS_DEVICE_NAME)
}

current_plot_id <- function() {
    .ps.Call("ps_graphics_current_plot_id")
}

# Create a recording of the current plot.
#
# This saves the plot's display list, so it can be used to re-render plots as
# necessary.
#' @export
.ps.graphics.record_plot <- function(id) {
    # Create the plot recording
    recording <- grDevices::recordPlot()

    # Add the recording to the persistent list
    add_recording(id, recording)

    invisible(NULL)
}

#' @export
.ps.graphics.render_plot_from_recording <- function(
    id,
    width,
    height,
    pixel_ratio,
    format,
    unit = "pixels"
) {
    path <- render_path(id, format)
    recording <- get_recording(id)

    if (is.null(recording)) {
        stop(sprintf(
            "Failed to render plot for plot `id` %s. Recording is missing.",
            id
        ))
    }

    # Replay the plot with the specified device.
    # `reloadPkgs` loads the packages of a recording restored from a suspend
    with_graphics_device(path, width, height, pixel_ratio, format, unit, {
        suppressWarnings(grDevices::replayPlot(recording, reloadPkgs = TRUE))
    })

    # Return path to generated plot file.
    invisible(path)
}

#' Whether a render error means the plot doesn't fit the device
#'
#' During a replay, R's size checks (e.g. "figure margins too large") don't
#' error. They mark the graphics state invalid, so the next drawing call fails
#' with "invalid graphics state". Those checks in `GNewPlot()` are the only
#' thing that invalidates a started plot, so the message reliably means "doesn't
#' fit". R's C code translates it through the grDevices catalog, which has no
#' translation for it today, so we check that catalog in case one is added.
#'
#' @export
.ps.graphics.is_too_small_message <- function(message) {
    target <- "invalid graphics state"
    message %in% c(target, gettext(target, domain = "grDevices"))
}

#' Run an expression with the specificed device activated.
#'
#' The device is guaranteed to close after the expression has run.
#'
#' @param path The file path to render output to.
#' @param width The plot width, in `unit`.
#' @param height The plot height, in `unit`.
#' @param pixel_ratio The device pixel ratio (e.g. 1 for standard displays, 2
#'   for retina displays)
#' @param format The output format (and therefore graphics device) to use.
#'   One of: `"png"`, `"svg"`, `"pdf"`, `"jpeg"`, or `"tiff"`.
#' @param unit The unit of `width` and `height`: `"pixels"` or `"inches"`.
#'   Inches are only valid for the vector formats `"svg"` and `"pdf"`.
with_graphics_device <- function(
    path,
    width,
    height,
    pixel_ratio,
    format,
    unit,
    expr
) {
    # Store handle to current device (i.e. us)
    old_dev <- grDevices::dev.cur()

    args <- finalize_device_arguments(
        format,
        width,
        height,
        pixel_ratio,
        unit
    )
    width <- args$width
    height <- args$height
    res <- args$res

    # Create a new graphics device.
    switch(
        format,
        "png" = device_png(
            filename = path,
            width = width,
            height = height,
            res = res
        ),
        "svg" = device_svg(
            filename = path,
            width = width,
            height = height
        ),
        "pdf" = device_pdf(
            filename = path,
            width = width,
            height = height
        ),
        "jpeg" = device_jpeg(
            filename = path,
            width = width,
            height = height,
            res = res
        ),
        "tiff" = device_tiff(
            filename = path,
            width = width,
            height = height,
            res = res
        ),
        stop("Internal error: Unknown plot `format`.")
    )

    # Ensure we turn off the device on the way out, this:
    # - Commits the plot to disk
    # - Resets us back as being the current device
    defer(utils::capture.output({
        grDevices::dev.off()
        if (old_dev > 1) {
            grDevices::dev.set(old_dev)
        }
    }))

    expr
}

use_ragg <- local({
    # Only check global option once per session
    delayedAssign("use_ragg", init_use_ragg())
    function() use_ragg
})

use_svglite <- local({
    # Only check global option once per session
    delayedAssign("use_svglite", init_use_svglite())
    function() use_svglite
})

init_use_ragg <- function() {
    option <- getOption("ark.ragg", default = TRUE)

    if (!isTRUE(option)) {
        # Bail on any non-`TRUE` option value
        return(FALSE)
    }

    if (!.ps.is_installed("ragg", minimum_version = "1.4.0")) {
        # Need support for `agg_record()`
        return(FALSE)
    }

    # We've seen examples where ragg is installed but is unable to be loaded due
    # to system library incompatibilites in its stack. If we can't load it, an
    # error is logged and we fall back to base R graphics.
    # https://github.com/posit-dev/ark/issues/917
    result <- try_load_namespace("ragg")
    if (!is.null(result)) {
        log_cant_load_namespace("ragg", result)
        return(FALSE)
    }

    TRUE
}

init_use_svglite <- function() {
    option <- getOption("ark.svglite", default = TRUE)

    if (!isTRUE(option)) {
        # Bail on any non-`TRUE` option value
        return(FALSE)
    }

    if (!.ps.is_installed("svglite")) {
        return(FALSE)
    }

    result <- try_load_namespace("svglite")
    if (!is.null(result)) {
        log_cant_load_namespace("svglite", result)
        return(FALSE)
    }

    TRUE
}

#' Create a device to shadow
#'
#' For both ragg and png, we are hopeful that providing a `res` of the default
#' resolution should not affect the render time results much (since we are just
#' writing display list instructions), even if at render time we can actually
#' support a `pixel_ratio` of 2x the default resolution. We simply don't know
#' the pixel ratio at this point.
device_shadow <- function() {
    if (use_ragg()) {
        # For the shadow ragg device, we use a special device that only captures
        # the display list, it doesn't actually do any rendering!
        ragg::agg_record(
            res = default_resolution_in_pixels_per_inch()
        )
    } else {
        # For the shadow png device, we need a dummy file to write to,
        # even though we never look at it. We only utilize the png device for
        # the action of recording the display list.
        directory <- render_directory()
        filename <- file.path(directory, "dummy-plot.png")

        withCallingHandlers(
            grDevices::png(
                filename = filename,
                type = default_device_type(),
                res = default_resolution_in_pixels_per_inch()
            ),
            warning = function(w) {
                stop("Error creating graphics device: ", conditionMessage(w))
            }
        )
    }
}

device_png <- function(filename, width, height, res) {
    if (use_ragg()) {
        ragg::agg_png(
            filename = filename,
            width = width,
            height = height,
            res = res
        )
    } else {
        grDevices::png(
            filename = filename,
            width = width,
            height = height,
            res = res,
            type = default_device_type()
        )
    }
}

device_svg <- function(filename, width, height) {
    if (use_svglite()) {
        svglite::svglite(
            filename = filename,
            width = width,
            height = height
        )
    } else {
        grDevices::svg(
            filename = filename,
            width = width,
            height = height
        )
    }
}

device_pdf <- function(filename, width, height) {
    grDevices::pdf(
        file = filename,
        width = width,
        height = height
    )
}

device_jpeg <- function(filename, width, height, res) {
    if (use_ragg()) {
        ragg::agg_jpeg(
            filename = filename,
            width = width,
            height = height,
            res = res
        )
    } else {
        grDevices::jpeg(
            filename = filename,
            width = width,
            height = height,
            res = res,
            type = default_device_type()
        )
    }
}

device_tiff <- function(filename, width, height, res) {
    if (use_ragg()) {
        ragg::agg_tiff(
            filename = filename,
            width = width,
            height = height,
            res = res
        )
    } else {
        grDevices::tiff(
            filename = filename,
            width = width,
            height = height,
            res = res,
            type = default_device_type()
        )
    }
}

finalize_device_arguments <- function(
    format,
    width,
    height,
    pixel_ratio,
    unit = "pixels"
) {
    if (identical(unit, "inches")) {
        if (format == "svg" || format == "pdf") {
            # The size is already in the inches these devices expect, and is
            # exact: `pixel_ratio` must not scale the page.
            return(list(res = NULL, width = width, height = height))
        }

        stop(sprintf(
            "Sizes in inches are only supported for vector formats, not `%s`.",
            format
        ))
    }

    if (format == "png" || format == "jpeg" || format == "tiff") {
        # These devices require `width` and `height` in pixels, which is what
        # they are provided in already. For pixel based devices, all relevant
        # values are upscaled by `pixel_ratio`.
        #
        # `res` is nominal resolution specified in pixels-per-inch (ppi).
        # Round to whole pixels, since `pixel_ratio` can be fractional.
        return(list(
            res = default_resolution_in_pixels_per_inch() * pixel_ratio,
            width = round(width * pixel_ratio),
            height = round(height * pixel_ratio)
        ))
    }

    if (format == "svg" || format == "pdf") {
        # These devices require `width` and `height` in inches, but they are
        # provided to us in pixels, so we have to perform a conversion here.
        # For vector based devices, providing the size in inches implicitly
        # tells the device the relative size to use for things like text,
        # since that is the absolute unit (pts are based on inches).
        #
        # Thomas says the math for `width` and `height` here are correct, i.e.
        # we don't also multiply `default_resolution_in_pixels_per_inch()` by
        # `pixel_ratio` like we do above, which would have made it cancel out of
        # the equation below.
        #
        # There is no `res` argument for these devices.
        return(list(
            res = NULL,
            width = width *
                pixel_ratio /
                default_resolution_in_pixels_per_inch(),
            height = height *
                pixel_ratio /
                default_resolution_in_pixels_per_inch()
        ))
    }

    stop("Internal error: Unknown plot `format`.")
}

#' Default screen resolution in PPI (pixels per inch)
#'
#' 96 on all platforms, which is the logical screen DPI at 100% display scaling
#' and matches RStudio. High-DPI displays are handled separately through
#' `pixel_ratio`.
#'
#' This corresponds to a scaling factor that tries to make things that appear
#' "on screen" be as close to the size in which they are actually printed at,
#' which has always been tricky.
default_resolution_in_pixels_per_inch <- function() {
    .ps.Call("ps_graphics_default_dpi")
}

#' Determines the default device `type` for png, jpeg, and tiff
#'
#' Only applicable when ragg is not in use
default_device_type <- function() {
    switch(
        system_os(),
        macos = default_device_type_macos(),
        windows = default_device_type_windows(),
        linux = default_device_type_linux(),
        # Treat `other` as linux
        other = default_device_type_linux()
    )
}

#' On MacOS, we prefer Quartz
#'
#' At one point we considered preferring Cairo, but `capabilities("cairo")`
#' isn't a reliable signal of whether or not you have Cairo support, because
#' surprisingly you also need xquartz installed as well, i.e. with `brew install
#' --cask xquartz`. Confusingly you don't need that to use the `"quartz"` type.
#' https://github.com/posit-dev/positron/issues/913
#' https://github.com/posit-dev/positron/issues/2919
#'
#' From https://cran.r-project.org/doc/manuals/r-release/R-admin.html#Installing-R-under-macOS-1:
#' "Various parts of the build require XQuartz to be installed...This is also
#' needed for some builds of the cairographics-based devices...such as
#' png(type = "cairo") and svg()..."
#'
#' To avoid this issue for Mac users, we don't even consider Cairo in our
#' fallback path. It seems unlikely we'd ever get past `"quartz"` as the
#' fallback anyways, it's probably installed on all Macs.
default_device_type_macos <- function() {
    if (has_aqua()) {
        "quartz"
    } else if (has_x11()) {
        "Xlib"
    } else {
        stop_no_plotting_capabilities()
    }
}

#' On Windows, we prefer Cairo
#'
#' According to Thomas, this is much preferred over the default on Windows,
#' which uses the Windows GDI. We don't even offer that as a fallback.
default_device_type_windows <- function() {
    if (has_cairo()) {
        "cairo"
    } else {
        stop_no_plotting_capabilities()
    }
}

#' On Linux, we prefer Cairo
#'
#' This is the default there, and we have no reason to move away from it.
default_device_type_linux <- function() {
    if (has_cairo()) {
        "cairo"
    } else if (has_x11()) {
        "Xlib"
    } else {
        stop_no_plotting_capabilities()
    }
}

stop_no_plotting_capabilities <- function() {
    stop("This version of R wasn't built with plotting capabilities")
}

# A persistent list mapping plot `id`s to their display list recording.
# Used for replaying recordings under a new device or new width/height/resolution.
RECORDINGS <- list()

# Retrieves a recording by its `id`
#
# Returns `NULL` if no recording exists
get_recording <- function(id) {
    RECORDINGS[[id]]
}

add_recording <- function(id, recording) {
    RECORDINGS[[id]] <<- recording
}

# Called when a plot comm is closed by the frontend
remove_recording <- function(id) {
    RECORDINGS[[id]] <<- NULL
}

# The IDs of the recordings, oldest first
recording_ids <- function() {
    as.character(names(RECORDINGS))
}

# Replays the recording `id` on the Ark device, opening it if needed. Like
# `.ps.graphics.replay_quietly()`, discards all output.
replay_on_device <- function(id) {
    devices <- grDevices::dev.list()
    index <- devices[names(devices) == ARK_GRAPHICS_DEVICE_NAME]
    if (length(index)) {
        grDevices::dev.set(index[[1]])
    } else {
        .ark.graphics.device()
    }

    utils::capture.output(
        suppressMessages(suppressWarnings(
            grDevices::replayPlot(get_recording(id), reloadPkgs = TRUE)
        ))
    )
    invisible(NULL)
}

render_directory <- function() {
    directory <- file.path(tempdir(), "positron-plot-renderings")
    ensure_directory(directory)
    directory
}

render_path <- function(id, format) {
    directory <- render_directory()
    file <- paste0("render-", id, ".", format)
    file.path(directory, file)
}
