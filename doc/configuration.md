# Introduction

This guide details Ark's configuration.

# Ark CLI

## `--session-mode`

The mode in which the session is running: `console` (the default), `notebook`, or `background`.

`console` mode is meant for a rich frontend with an interactive console, like Positron. `notebook` mode is meant for standard Jupyter frontends, and is what `ark --install` puts in the generated kernelspec. `background` mode is for sessions that aren't connected to any UI.

Console and notebook modes differ in how some output is reported to the frontend:

- Errors. A Jupyter error message carries the error message in `evalue` and the backtrace in `traceback`. In console mode these are sent as-is. In notebook mode the error message is also prepended to `traceback`, because frontends such as JupyterLab only display `traceback` when it is present, discarding `evalue`. Without the prepend the error message wouldn't show at all.

- Autoprint of intermediate expressions. When a single request contains several top-level expressions (e.g. `a` and `b` in `a; b; c`), console mode streams each intermediate result to the frontend, matching R behaviour. Notebook mode emits only the last expression's result, matching how a notebook cell is typically evaluated by Jupyter kernels.

## `--global-options`

A JSON object that maps R option names to values. Each value must be a boolean, a number, a string, or an array of strings. Ark sets an array of strings as a character vector. Ark sets a number without a decimal point or exponent as an R integer, or as a double if it is outside the range of R integers. Ark sets other numbers, such as `2.0`, as doubles. For example:

```sh
ark --global-options '{"ark.ragg": false, "positron.show_last_value": true}'
```

Invalid input does not stop R from starting. Ark ignores an argument that is not a valid JSON object, and an entry whose value has an incorrect type. If R does not accept a value, for example `digits = 100`, ark does not set that option. In each case, ark writes a message to its log only, and the console shows no message.

Ark sets these options when R starts, before it runs the startup file and the site and user `.Rprofile`. An option that is also set in `.Rprofile` takes the `.Rprofile` value.

After `.Rprofile` runs, ark always sets the base R options under *Overrides* below, such as `max.print`. This replaces a value from `--global-options` too. To keep a value from `--global-options`, also list the option in `ark.protected_options`. For example:

```sh
ark --global-options '{"max.print": 5000, "ark.protected_options": ["max.print"]}'
```

Positron uses this argument to pass its `positron.r.*` settings for the Ark options below.

# Ark options

Each option below has a "Positron setting" line. It gives the Positron setting that sets the option, or `none` and the reason that the option has no setting. A Positron setting takes effect when a new R session starts. A value set in `.Rprofile` takes precedence over the setting.

## `ark.error_entrace`

A boolean, with a default value of `TRUE`.

If `TRUE`, errors will be entraced by `rlang::entrace()` if rlang is installed. This often results in more informative backtraces.

Positron setting: `positron.r.errors.entrace`.

## `ark.ragg`

A boolean, with a default of `TRUE`.

If `TRUE` and if ragg \>=1.4.0 is installed, then ragg will be used for graphics generation. In particular:

-   ragg will be used for generating the display list of "plot instructions" regardless of the render type.

-   ragg will be used for generating graphics for png, jpeg, and tiff formats.

Otherwise, the corresponding device from grDevices will be used.

This option is only checked once per session, we recommend that you place it in an `.Rprofile` if you need to modify it.

Positron setting: `positron.r.graphics.ragg`.

## `ark.suspend.compress`

A boolean, with a default value of `FALSE`.

If `TRUE`, Ark compresses the objects it saves when the session is suspended, with zstd level 1. The files are about 40% smaller and the save takes 1.5 to 2 times as long.

Ark reads this option each time the session is suspended.

Positron setting: none. The suspend protocol has no field for compression, and the supervisor's cache size limit is the usual reason to want it. If the limit proves too tight, compression can become a supervisor setting passed in `suspend_request`.

## `ark.svglite`

A boolean, with a default value of `TRUE`.

If `TRUE` and if svglite is installed, then svglite will be used for rendering SVG graphics.

Otherwise, `grDevices::svg()` will be used.

This option is only checked once per session, we recommend that you place it in an `.Rprofile` if you need to modify it.

Positron setting: `positron.r.graphics.svglite`.

## `ark.resource_namespaces`

A boolean. It has no default value, and ark treats the unset option as a third state.

If `TRUE`, virtual documents will be generated for packages without source references for usage during debugging. Ark generates them for the packages that are loaded at startup, and for each package that loads later.

If unset, ark does not generate virtual documents when packages load, because they use more memory (posit-dev/positron#5050). The first call to `debug()` or `debugonce()` sets the option to `TRUE` and generates virtual documents for the loaded packages.

If `FALSE`, ark does not generate virtual documents, and `debug()` does not change the option.

Positron setting: none. Ark reads this option at startup before it sources `.Rprofile`, so a setting would take precedence over `.Rprofile`. Also, a boolean setting cannot show the unset state.

## `ark.html_widget.deduplicate`

A boolean, with a default value of `FALSE`.

Controls whether shared JavaScript/CSS dependencies of HTML widgets (e.g. plotly.js) are inlined only once per session when widgets are rendered as self-contained HTML in notebook output.

When `FALSE` (the default), every widget carries its own copy of its dependencies. This is required by frontends that isolate each cell's output, such as Positron's notebook view, where a later widget cannot reach assets loaded by an earlier cell.

Set to `TRUE` only on frontends that render all cell outputs into a shared DOM (e.g. classic Jupyter or JupyterLab), where it keeps notebooks smaller by avoiding repeated copies of large dependencies.

Positron setting: none. Positron's notebook view requires `FALSE`.

## `ark.source_hook`

A boolean, with a default value of `TRUE`.

If `TRUE`, ark's `source()` hook injects debugger breakpoints into the sourced file. If `FALSE`, the hook calls the original base R `source()`.

Positron setting: `positron.r.debugging.breakpointsInSourcedFiles`.

## `ark.debugger.filter_debug_output`

A boolean, with a default value of `TRUE`.

If `TRUE`, ark removes the lines that R prints when the debugger stops or steps (`Called from:`, `debug at`, and `debug:`) from the console output.

Positron setting: `positron.r.debugging.filterDebugOutput`.

## `ark.debugger.show_hidden_frames`

`TRUE`, `FALSE`, or a character vector, with a default value of `FALSE`.

Controls which hidden frames the debugger shows in the call stack. A character vector names the categories to show:

-   `"fenced"`: frames between the `..stacktraceon..` and `..stacktraceoff..` sentinels.

-   `"internal"`: internal condition-handling frames, such as `.handleSimpleError()`.

`TRUE` shows both categories. `FALSE` shows neither.

Positron setting: `positron.r.debugging.showHiddenFrames`, a list of categories.

## `ark.plot.width` and `ark.plot.height`

Positive numbers, in inches. They have no default value.

They set the size of plots that ark sends as Jupyter output, for example in notebooks. They do not change plots in Positron's Plots pane. A `fig-width` or `fig-height` from the cell takes precedence over these options. Without either one, plots use the size that the frontend requests, or 800 by 600 pixels.

Positron setting: `positron.r.inlinePlots.width` and `positron.r.inlinePlots.height`.

## `ark.plot.pixel_ratio`

A positive number, with no default value.

It sets the pixel ratio of plots that ark sends as Jupyter output. Without it, plots use the pixel ratio that the frontend requests, or `1`.

Positron setting: `positron.r.inlinePlots.pixelRatio`.

# Positron options

## `positron.show_last_value`

A boolean, with a default value of `FALSE`.

If `TRUE`, the special `.Last.value` will be shown in Positron's Variables pane.

Positron setting: `positron.r.variables.showLastValue`.

# R options

Ark overrides a number of R options during startup, *after* sourcing the user's `.Rprofile`. When an option is `NULL`, we know the user hasn't set it and we apply our default. However, a subset of base R options have non-`NULL` defaults, which makes it impossible to reliably detect user overrides. For those options, you can list them in `ark.protected_options` to tell Positron to preserve the existing value (either R's default or the value set in Rprofile).

## `ark.protected_options`

A character vector of option names that Positron should leave alone. Set this in your `.Rprofile` to prevent Positron from overriding specific options. Accepted values are the option names listed under *Overrides* below. It can also be used for any of the options listed under *Defaults* to preserve their `NULL` default. For example:

```r
options(
  ark.protected_options = c("browser", "editor", "max.print")
)
```

This is an advanced option. Some Positron functionality might no longer work as expected when protected options are changed.

Positron setting: none. This option is an escape hatch that can break Positron features, and it can only keep R's default value. Set it in `.Rprofile`, together with the options that it protects.

## Overrides

These base R options have non-`NULL` defaults, so we can't detect user overrides by checking for `NULL`. They are always set unless listed in `ark.protected_options`.

- **`editor`** — Opens files in the Positron editor. Used by `edit()`, `file.edit()`, etc.
- **`browser`** — Routes URLs through Positron's URL handler (`ps_browse_url`). Handles help pages, web URLs, and file paths.
- **`askpass`** — Prompts for passwords through Positron's UI. Same approach as RStudio (see `?rstudioapi::askForPassword`).
- **`connectionObserver`** — Integrates with Positron's Connections pane.
- **`device`** — Set to `".ark.graphics.device"`, the function name that `dev.new()` and `GECurrentDevice()` look for when creating a new graphics device.
- **`max.print`** — Set to `1000` (R's own default is `99999`). Limits console output to avoid overwhelming the display.

## Defaults

These options are only set when the user has *not* already defined them (e.g. in `.Rprofile`). This allows users to simply set the option to any value to override Positron's default. They can also be listed in `ark.protected_options` to keep the option as `NULL`.

- **`help_type`** — Set to `"html"`. Displays help pages as HTML rather than plain text.
- **`help.htmltoc`** - Set to `FALSE`. If left unset, would result in a poorly styled table of contents being generated in Positron's Help pane. Only applicable in R >=4.6.0.
- **`viewer`** — Displays HTML content in Positron's Viewer pane. Used by htmlwidgets, Shiny gadgets, etc.
- **`shiny.launch.browser`** — Set to a function that shows the Shiny app URL in Positron's Viewer pane. Set `options(shiny.launch.browser = TRUE)` in your `.Rprofile` to open Shiny apps in the system browser instead. Note that `TRUE` causes Shiny to use the `browser` option, which defaults to Positron's viewer, so you may also want to protect `browser`.
- **`plumber.docs.callback`** — Set to a function that shows Plumber API docs in Positron's Viewer pane.
- **`profvis.print`** — Set to a function that renders profvis output and displays it in Positron's Viewer pane.
