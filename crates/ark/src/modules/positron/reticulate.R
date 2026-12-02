#' @export
.ps.reticulate_open <- function(input = "") {
    .ps.Call("ps_reticulate_open", input)
}

#' Called by the front-end right before starting the reticulate session.
#'
#' At this point it should be fine to load Python if it's not loaded, and
#' check if it can be started and if necessary packages are installed.
#' @export
.ps.rpc.reticulate_check_prerequisites <- function() {
    # This should return a list with the following fields:
    # python: NULL or string
    # venv: NULL or string
    # embeddedInterpreter: interpreter version, implementation, and architecture
    # error: NULL or string

    config <- tryCatch(
        {
            reticulate::py_discover_config()
        },
        error = function(err) {
            err
        }
    )

    if (inherits(config, "error")) {
        # py_discover_config() can fail if the user forced a Python session
        # via RETICULATE_PYTHON, but this version doesn't exist.
        return(list(error = conditionMessage(config)))
    }

    # Starting with reticulate v1.41, `py_discover_config()` is NULL if reticulate
    # didn't find a forced python environment and will eventually use `uv` to
    # install and manage environments.
    version <- utils::packageVersion("reticulate")
    if (version <= "1.40.0" && (is.null(config) || is.null(config$python))) {
        # The front-end will offer to install Python.
        return(list(python = NULL, error = NULL))
    }

    # Check that python can be loaded, if it can't we will throw
    # an error, which is unrecoverable.
    config <- tryCatch(
        {
            # With reticulate >= v1.41.0, (if the previous config was NULL) this will trigger
            # an installation of `uv` and the creation of a temporary virtual environment for
            # the current session.
            # This may take a while, if `uv` has a lot of work to do (like downloading a bunch of packages).
            # Positron UI will display a progress bar and handle the timeout.
            reticulate::py_config()
        },
        error = function(err) {
            err
        }
    )

    python <- config$python
    venv <- config$virtualenv

    if (inherits(config, "error")) {
        return(list(
            python = python,
            venv = venv,
            error = conditionMessage(config)
        ))
    }

    # py_config() above has initialized Python successfully.
    # Do not import ipykernel here: it would cache the project's copy before the
    # bundle is added to sys.path.
    embeddedInterpreter <- reticulate::py_run_string(
        "
import platform
import sys
import sysconfig

info = {
    'version': {
      'major': sys.version_info.major,
      'minor': sys.version_info.minor,
    },
    'implementation': sys.implementation.name,
    # On Windows, machine() describes the host, which may be running x64 Python under emulation.
    'architecture': (
        sysconfig.get_platform().replace('win-', '')
        if sys.platform == 'win32' else platform.machine().lower()
    ),
}
",
        local = TRUE
    )$info

    list(
        python = config$python,
        venv = venv,
        embeddedInterpreter = embeddedInterpreter,
        error = NULL
    )
}

#' @export
.ps.rpc.reticulate_start_kernel <- function(
    kernelPath,
    connectionFile,
    logFile,
    logLevel,
    pythonPath = character()
) {
    # Starts an IPykernel in a separate thread with information provided by
    # the caller.
    # It it's essentially executing the kernel startup script:
    # https://github.com/posit-dev/positron/blob/main/extensions/positron-python/python_files/positron/positron_language_server.py
    # and passing the communication files that Positron Jupyter's Adapter sets up.
    tryCatch(
        {
            # PYTHONPATH cannot change an already initialized interpreter. Apply
            # the launcher's paths directly, preserving their precedence.
            sys <- reticulate::import("sys", convert = FALSE)
            for (path in rev(pythonPath)) {
                sys$path$insert(0L, path)
            }
            reticulate:::py_run_file_on_thread(
                file = kernelPath,
                args = c(
                    "-f",
                    connectionFile,
                    "--logfile",
                    logFile,
                    "--loglevel",
                    logLevel,
                    "--session-mode",
                    "console"
                )
            )
            # Empty string means that no error happened.
            ""
        },
        error = function(err) {
            conditionMessage(err)
        }
    )
}

#' @export
.ps.rpc.reticulate_id <- function() {
    .ps.Call("ps_reticulate_id")
}

# Show matplotlib figures made from R in the Plots pane instead of a native
# window (posit-dev/positron#6837). Like RStudio's `SessionReticulate.R`, render
# with `agg` and draw the image on the R device. reticulate runs these hooks once
# per module, on R's main thread.
local({
    for (module in c("matplotlib", "matplotlib.pyplot", "matplotlib.pylab")) {
        setHook(
            paste("reticulate", module, "load", sep = "::"),
            function(...) reticulate_matplotlib_on_load()
        )
    }
})

reticulate_matplotlib_on_load <- function() {
    # Keep a backend set by the user or by a running Python console, which
    # would stop plotting if we switched the shared backend to `agg`.
    if (nzchar(Sys.getenv("MPLBACKEND"))) {
        return(invisible())
    }

    # reticulate's knitr engine manages matplotlib output itself.
    if (isTRUE(getOption("knitr.in.progress"))) {
        return(invisible())
    }

    sys <- reticulate::import("sys", convert = TRUE)
    modules <- names(sys$modules)

    if ("matplotlib" %in% modules) {
        matplotlib <- reticulate::import("matplotlib", convert = FALSE)
        if ("matplotlib.pyplot" %in% modules) {
            matplotlib$pyplot$switch_backend("agg")
        } else {
            matplotlib$use("agg", force = TRUE)
        }
    }

    for (module in c("matplotlib.pyplot", "matplotlib.pylab")) {
        if (module %in% modules) {
            imported <- reticulate::import(module, convert = FALSE)
            reticulate_matplotlib_wrap_show(imported)
        }
    }

    invisible()
}

# Replaces `module.show()` so calls from R's main thread draw on the R device.
# Other threads, and other backends chosen later, keep the original.
reticulate_matplotlib_wrap_show <- function(module) {
    if (reticulate::py_has_attr(module$show, "_positron_original_show")) {
        return(invisible())
    }

    helpers <- reticulate::py_run_string(
        local = TRUE,
        convert = FALSE,
        "
def wrap_show(original_show, r_show):
    import threading
    import matplotlib

    def show(*args, **kwargs):
        on_main = threading.current_thread() is threading.main_thread()
        if on_main and matplotlib.get_backend().lower() == 'agg':
            return r_show()
        return original_show(*args, **kwargs)
    show.__doc__ = original_show.__doc__
    show._positron_original_show = original_show
    return show
"
    )

    module$show <- helpers$wrap_show(module$show, reticulate_matplotlib_show)
    invisible()
}

# Draws each open matplotlib figure on the current R device, then closes it.
reticulate_matplotlib_show <- function() {
    plt <- reticulate::import("matplotlib.pyplot", convert = FALSE)
    np <- reticulate::import("numpy", convert = FALSE)
    agg <- reticulate::import(
        "matplotlib.backends.backend_agg",
        convert = FALSE
    )

    numbers <- reticulate::py_to_r(plt$get_fignums())
    if (length(numbers) == 0) {
        return(invisible())
    }

    # Opens a device if none is open, so the figure gets the device size.
    size <- grDevices::dev.size(units = "in")

    # Render at twice the default resolution so the image is sharp on
    # high-DPI screens. The pixel ratio of the Plots pane is not known here.
    dpi <- default_resolution_in_pixels_per_inch() * 2

    for (number in numbers) {
        figure <- plt$figure(number)
        figure$set_size_inches(size[[1]], size[[2]])
        figure$set_dpi(dpi)
        # Figures made under another backend have no pixel buffer of their own.
        canvas <- agg$FigureCanvasAgg(figure)
        canvas$draw()
        pixels <- reticulate::py_to_r(np$asarray(canvas$buffer_rgba()))
        plt$close(figure)

        image <- grDevices::as.raster(pixels, max = 255L)
        reticulate_draw_raster(image)
    }

    invisible()
}

reticulate_draw_raster <- function(image) {
    old <- graphics::par(
        xaxt = "n",
        yaxt = "n",
        xaxs = "i",
        yaxs = "i",
        mar = c(0, 0, 0, 0),
        oma = c(0, 0, 0, 0),
        xpd = NA
    )
    on.exit(graphics::par(old), add = TRUE)

    graphics::plot.new()
    graphics::rasterImage(image, 0, 0, 1, 1)
}
