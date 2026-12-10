#
# init.R
#
# Copyright (C) 2024 Posit Software, PBC. All rights reserved.
#
#

import_positron <- function(exprs) {
    init_positron()

    # Namespace is created by the sourcer of this file
    ns <- parent.env(environment())

    source(exprs = exprs, local = ns)
    export(exprs, from = ns, to = as.environment("tools:positron"))
}

import_positron_path <- function(path) {
    ns <- parent.env(environment())

    source(path, local = ns)
    export_path(path, from = ns, to = as.environment("tools:positron"))
}

init_positron <- function() {
    # Already initialised if we're on the search path
    if ("tools:positron" %in% search()) {
        return()
    }

    # Create environment for functions exported on the search path
    attach(list(), name = "tools:positron")
}

export <- function(exprs, from, to) {
    for (name in exported_names(exprs)) {
        to[[name]] <- from[[name]]
    }
}

export_path <- function(path, from, to) {
    exprs <- parse(path, keep.source = TRUE)
    export(exprs, from, to)
}

exported_names <- function(exprs) {
    data <- utils::getParseData(exprs)

    # If `keep.source` was `FALSE`
    if (is.null(data)) {
        return(character())
    }

    exported <- character()
    exported_locs <- which(data$text == "#' @export")

    for (loc in exported_locs) {
        # The data frame is arranged in token order but contains AST nodes
        # too (indicated in the `token` column as `expr`). Skip nodes until
        # next symbol. Should normally be `loc + 2L` but we try not to make
        # assumptions about the AST.
        while (data$token[[loc]] != "SYMBOL") {
            loc <- loc + 1L
        }
        exported <- c(exported, data$text[[loc]])
    }

    exported
}

import_rstudio <- function(exprs) {
    init_rstudio()

    env <- rstudio_ns()

    source(exprs = exprs, local = env)
    export(exprs, from = env, to = as.environment("tools:rstudio"))
}

import_rstudio_path <- function(path) {
    env <- rstudio_ns()

    source(path, local = env)
    export_path(path, from = env, to = as.environment("tools:rstudio"))
}

init_rstudio <- function() {
    # Already initialised if we're on the search path
    if ("tools:rstudio" %in% search()) {
        return()
    }

    # Create environment for the rstudio namespace.
    # It inherits from the positron namespace.
    parent <- parent.env(environment())
    rstudio_ns <- new.env(parent = parent)

    # Create environment for functions exported on the search path.
    # Store the namespace there for convenience, so it survives sourcing
    # the modules file again.
    attach(list(.__rstudio_ns__. = rstudio_ns), name = "tools:rstudio")

    # Override `rstudioapi::isAvailable()` so it thinks it's running under RStudio
    setHook(
        packageEvent("rstudioapi", "onLoad"),
        function(...) {
            ns <- asNamespace("rstudioapi")

            unlockBinding("isAvailable", ns)
            on.exit(lockBinding("isAvailable", ns))

            # TODO: Should check for `version_needed`
            body(ns$isAvailable) <- TRUE
        }
    )
}

rstudio_ns <- function() {
    as.environment("tools:rstudio")[[".__rstudio_ns__."]]
}


# Tools used in this file. Must stay here to be self-contained.

.ps.Call <- function(.NAME, ...) {
    .Call(.NAME, ..., PACKAGE = "(embedding)")
}

defer <- function(expr, envir = parent.frame(), after = FALSE) {
    thunk <- as.call(list(function() expr))
    do.call(
        on.exit,
        list(thunk, add = TRUE, after = after),
        envir = envir
    )
}

# Singleton for cached objects. Only create it if it doesn't exist because
# `init.R` might be sourced multiple times.
if (!exists("the", inherits = FALSE)) {
    the <- new.env(parent = emptyenv())

    the$cli_version <- NULL
}

lock_environments <- function() {
    ns <- parent.env(environment())
    lockEnvironment(ns)
    lockEnvironment(as.environment("tools:positron"))
    lockEnvironment(rstudio_ns())
    lockEnvironment(as.environment("tools:rstudio"))
}

# `initialize_errors()` is called separately in an unsafe context because it
# doesn't support being called with condition handlers on the stack
initialize <- function() {
    initialize_eval()
    initialize_debug()
    initialize_hooks()
    initialize_hooks_source()
    initialize_fork_guard()
    initialize_suspend()
}
