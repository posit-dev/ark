#
# help.R
#
# Copyright (C) 2023-2025 Posit Software, PBC. All rights reserved.
#
#

# A wrapper around `help()` that works for our specific use cases:
# - Picks up devtools `help()` if the shim is on the search path.
# - Expects that `topic` and `package` don't require NSE and are just strings or `NULL`.
# - Works around a pkgload NSE bug that has been fixed, but many people won't have
#   (https://github.com/r-lib/pkgload/pull/267).
# - Hardcodes a request for HTML help results.
help <- function(topic, package = NULL) {
    if ("devtools_shims" %in% search()) {
        help <- as.environment("devtools_shims")[["help"]]
    } else {
        help <- utils::help
    }

    # Since `topic` and `package` are strings (or `NULL`), we wrap them in `()` to tell the
    # special NSE semantics of `help()` to evaluate them rather than deparse them.
    if (is.null(package)) {
        # Use an explicit `NULL` to ensure this always works with dev help
        # https://github.com/r-lib/pkgload/pull/267
        help(topic = (topic), package = NULL, help_type = "html")
    } else {
        help(topic = (topic), package = (package), help_type = "html")
    }
}

#' Start R's dynamic HTTP help server; returns the chosen port (invisibly)
#'
#' If the help server is already started, the port already in use is returned
#' (due to using `start = NA`).
#'
#' R picks candidate ports with `runif()`, so we preserve the user's RNG state.
#' @export
.ps.help.startOrReconnectToHelpServer <- function() {
    global <- globalenv()
    seed <- get0(".Random.seed", envir = global, inherits = FALSE)
    defer(
        if (is.null(seed)) {
            suppressWarnings(rm(".Random.seed", envir = global))
        } else {
            assign(".Random.seed", seed, envir = global)
        }
    )

    suppressMessages(tools::startDynamicHelp(start = NA))
}

# Show help on a topic. Returns a logical value indicating whether help was
# found.
#' @export
.ps.help.showHelpTopic <- function(topic, package = NULL) {
    if (is.null(package)) {
        info <- split_topic(topic)
        topic <- info$topic
        package <- info$package
    }

    # A package can be removed between offering a suggestion and opening it.
    results <- tryCatch(help(topic, package), error = function(err) character())

    # If we found results of any kind, show them.
    # If we are running ark tests, don't show the results as this requires
    # `ps_browse_url()` which needs a full `Console` instance.
    if (length(results) > 0 && !in_ark_tests()) {
        print(results)
    }

    # Return whether we found any help.
    length(results) > 0
}

# Search all installed help documentation and show R's native HTML results page.
# Returns whether the results page was requested.
#' @export
.ps.help.searchHelp <- function(query) {
    url <- .ps.help.searchUrl(query)
    if (is.null(url)) {
        return(FALSE)
    }

    # Tests have no `Console` to receive the navigation.
    if (in_ark_tests()) {
        return(TRUE)
    }

    # Browse directly, not through `options(browser)`: the Help pane must receive the
    # navigation even if the user has set a different browser.
    isTRUE(.ps.Call("ps_browse_url", url))
}

# Build the help server URL that runs `help.search()` for `query`. Each query has
# its own URL, so a new search is never mistaken for the page already shown, and
# Back and reload show the right results. (`print()` of an `hsearch` object always
# browses the same `Search?objects=1` URL, which serves only the latest search.)
# Returns `NULL` when there is nothing to search or nowhere to show the results.
.ps.help.searchUrl <- function(query) {
    query <- trimws(query)
    if (!nzchar(query)) {
        return(NULL)
    }

    # Refresh R's search database; without one, `help.search()` finds nothing.
    if (!.ps.help.searchIndex(build = FALSE)) {
        return(NULL)
    }

    port <- .ps.help.startOrReconnectToHelpServer()
    if (port <= 0L) {
        return(NULL)
    }

    sprintf(
        "http://127.0.0.1:%d/doc/html/Search?pattern=%s",
        port,
        utils::URLencode(.ps.help.searchPattern(query), reserved = TRUE)
    )
}

# Keep native regexp and fuzzy matching for valid patterns, but treat incomplete
# regexps (including R aliases such as `[.data.frame`) and operator queries such
# as `$` or `?` as literal text. An operator is a valid regexp, but it matches
# every help page, and a user who searches for one means the operator.
.ps.help.searchPattern <- function(query) {
    valid <- suppressWarnings(tryCatch(
        {
            grepl(query, "", ignore.case = TRUE)
            TRUE
        },
        error = function(err) FALSE
    ))
    if (!valid || !grepl("[[:alnum:]]", query)) {
        query <- gsub("([][{}()+*^$|\\\\?.])", "\\\\\\1", query)
    }
    # The results page shows the pattern without HTML escaping, so the pattern must not
    # contain a `<` that opens a tag (as in `<script>`). The start-of-word anchor `\<`
    # (a `<` after an odd number of backslashes) becomes the word boundary `\b`. Any
    # other `<` before a tag character becomes `\x3C`, which matches the same text.
    # A `<` before anything else (`<-`, `<=`, `%<>%`) is plain text and stays as is.
    query <- gsub(
        "(?<!\\\\)((?:\\\\\\\\)*)\\\\<",
        "\\1\\\\b",
        query,
        perl = TRUE
    )
    gsub("<(?=[[:alpha:]/!?])", "\\\\x3C", query, perl = TRUE)
}

# Refresh native R's search database when library metadata changes, retaining its
# matches for a lazily built autocomplete index. Check library directories on each
# request, but scan package metadata at most once a minute unless the libraries or
# search settings change. This avoids
# per-package filesystem calls on every keystroke, especially on network libraries.
# In-place updates may take a minute to appear, on the next request after expiry.
# Failed rebuilds use the same cooldown, then retry even if metadata is unchanged.
# With `build = FALSE`, returns whether R's search database is usable; otherwise
# returns the autocomplete index, or `NULL` if there is none.
.ps.help.searchIndex <- local({
    signature <- NULL
    metadata_signature <- NULL
    last_checked <- -Inf
    matches <- NULL
    index <- NULL

    function(build = TRUE) {
        libraries <- .libPaths()
        current <- list(
            libraries = libraries,
            files = file.info(libraries)[,
                c("size", "mtime", "ctime"),
                drop = FALSE
            ],
            locale = Sys.getlocale("LC_CTYPE"),
            collation = Sys.getlocale("LC_COLLATE"),
            types = getOption("help.search.types")
        )
        now <- proc.time()[["elapsed"]]
        if (!identical(current, signature) || now - last_checked >= 60) {
            packages <- unlist(
                lapply(libraries, list.dirs, recursive = FALSE),
                use.names = FALSE
            )
            metadata <- unlist(
                lapply(
                    c("package.rds", "hsearch.rds", "vignette.rds", "demo.rds"),
                    function(name) file.path(packages, "Meta", name)
                ),
                use.names = FALSE
            )
            current_metadata <- file.info(metadata)[,
                c("size", "mtime", "ctime"),
                drop = FALSE
            ]
            last_checked <<- now
            if (
                !identical(current, signature) ||
                    !identical(current_metadata, metadata_signature) ||
                    is.null(matches)
            ) {
                # Record the attempt before rebuilding so errors cannot bypass the cooldown.
                signature <<- current
                metadata_signature <<- current_metadata
                index <<- NULL
                matches <<- tryCatch(
                    utils::help.search(
                        ".",
                        fields = "alias",
                        package = NULL,
                        rebuild = TRUE
                    )$matches,
                    error = function(err) NULL
                )
            }
        }

        if (!build) {
            return(invisible(!is.null(matches)))
        }
        if (is.null(matches)) {
            return(NULL)
        }
        if (is.null(index)) {
            help_matches <- matches[matches[, "Type"] == "help", , drop = FALSE]
            topics <- unique(data.frame(
                package = help_matches[, "Package"],
                label = help_matches[, "Entry"]
            ))
            labels <- tolower(topics$label)
            sorted <- order(labels, topics$package)
            index <<- list(
                labels = labels[sorted],
                topics = topics[sorted, , drop = FALSE]
            )
        }
        index
    }
})

# Return matching packages and literal aliases, ranked as in the search box:
# exact label, prefix, then substring; alphabetical within each group.
#' @export
.ps.help.getHelpTopics <- function(query, limit) {
    query <- tolower(trimws(query))
    if (!nzchar(query)) {
        return(data.frame(package = character(), label = character()))
    }
    index <- .ps.help.searchIndex()
    if (is.null(index)) {
        return(data.frame(package = character(), label = character()))
    }
    hits <- which(grepl(query, index$labels, fixed = TRUE))
    labels <- index$labels[hits]
    rank <- ifelse(
        labels == query,
        0L,
        ifelse(startsWith(labels, query), 1L, 2L)
    )
    index$topics[utils::head(hits[order(rank)], limit), , drop = FALSE]
}

# Resolve the package specifier, if there is one
split_topic <- function(topic) {
    separator <- regexpr("::", topic, fixed = TRUE)[[1L]]
    if (separator > 1L) {
        package <- substr(topic, 1L, separator - 1L)
        alias <- substring(topic, separator + 2L)
        # Preserve internal `pkg:::name` lookups, but keep literal `:` and `::`
        # aliases intact in `pkg:::` and `pkg::::`.
        if (
            nchar(alias) > 1L &&
                startsWith(alias, ":") &&
                !startsWith(alias, "::")
        ) {
            alias <- substring(alias, 2L)
        }
        return(list(topic = alias, package = package))
    }

    list(topic = topic, package = NULL)
}

# Expose the show help topic function as an RPC.
#' @export
.ps.rpc.showHelpTopic <- .ps.help.showHelpTopic

# Show a vignette. Returns a logical value indicating whether the vignette
# was found.
#' @export
.ps.rpc.showVignetteTopic <- function(topic) {
    # Resolve the package specifier.
    package <- NULL
    components <- strsplit(topic, "::")[[1L]]
    if (length(components) > 1L) {
        package <- components[[1L]]
        topic <- components[[2L]]
    }

    # Try to find the vignette; suppress warnings so we don't pollute the
    # console.
    results <- suppressWarnings(utils::vignette(topic, package = package))

    # If we found a vignette, show it.
    if ("vignette" %in% class(results)) {
        print(results)
        TRUE
    } else {
        FALSE
    }
}

#' @export
.ps.help.getHtmlHelpContents <- function(topic, package = NULL) {
    # If a package name is encoded into 'topic', split that here.
    if (grepl(":{2,3}", topic)) {
        parts <- strsplit(topic, ":{2,3}")[[1L]]
        package <- parts[[1L]]
        topic <- parts[[2L]]
    }

    # Get the help file associated with this topic.
    helpFiles <- help(topic, package)

    if (inherits(helpFiles, "dev_topic")) {
        getHtmlHelpContentsDev(helpFiles)
    } else {
        getHtmlHelpContentsInstalled(helpFiles, package)
    }
}

getHtmlHelpContentsInstalled <- function(helpFiles, package) {
    if (length(helpFiles) == 0) {
        return(NULL)
    }

    # If there are multiple hits for the same topic, right now we just choose the first
    # (which I believe goes with the most recently loaded package)
    helpFile <- helpFiles[[1L]]

    rd <- utils:::.getHelpFile(helpFile)

    # Set 'package' now if it was unknown.
    if (is.null(package)) {
        package <- getPackageNameFromHelpPath(helpFile)
    }

    # If still unknown, set to `""` for `Rd2HTML()`
    if (is.null(package)) {
        package <- ""
    }

    # Convert to html.
    htmlFile <- tempfile(fileext = ".html")
    on.exit(unlink(htmlFile), add = TRUE)
    tools::Rd2HTML(rd, out = htmlFile, package = package)
    contents <- readLines(htmlFile, warn = FALSE)
    paste(contents, collapse = "\n")
}

getPackageNameFromHelpPath <- function(path) {
    # Help paths are always of the form:
    # <libpath>/<package>/help/<topic>
    #
    # `<libpath>/<package>/help` should be a real path on the file system,
    # and points to the folder where the Rd database is stored. Note that
    # the full path of `<libpath>/<package>/help/<topic>` actually does NOT
    # exist on the file system, it's just a convention!
    #
    # `utils:::.getHelpFile()` utilizes the fact that `<package>` is always
    # relative to `<topic>` in a specific way, so we should be safe to do the
    # same.
    path_help <- dirname(path)
    path_package <- dirname(path_help)

    if (!file.exists(path_package)) {
        # Guard against nonexistent packages
        return(NULL)
    }

    package <- basename(path_package)

    package
}

getHtmlHelpContentsDev <- function(x) {
    tryCatch(
        getHtmlHelpContentsDevImpl(x),
        error = function(e) NULL
    )
}

# pkgload specific dev help when looking up help for an internal function
# while working on a package
getHtmlHelpContentsDevImpl <- function(x) {
    if (!"pkgload" %in% loadedNamespaces()) {
        # Refuse if we somehow get a dev topic but pkgload isn't loaded
        return(NULL)
    }

    directory <- positron_tempdir("help")
    path <- file.path(directory, "dev-contents.html")

    package_root <- find_package_root(x$path)
    macros <- load_macros(package_root)

    # - `no_links = TRUE` because we don't click links while looking at docs on hover
    # - `dynamic = FALSE` because we want the HTML to be static for the hover provider, it isn't connected to a help server
    tools::Rd2HTML(
        x$path,
        out = path,
        package = x$pkg,
        stages = x$stage,
        no_links = TRUE,
        dynamic = FALSE,
        macros = macros
    )

    contents <- readLines(path, warn = FALSE)
    paste(contents, collapse = "\n")
}

#' @export
.ps.help.previewRd <- function(rd_file) {
    # `/preview` causes this to be handled by preview_rd() in ark's help proxy.
    url <- sprintf("/preview?file=%s", rd_file)
    port <- tools:::httpdPort()
    url <- tools:::dynamicHelpURL(url, port)
    .ps.Call("ps_browse_url", as.character(url))
}

#' @export
.ps.help.browse_external_url <- function(url) {
    .ps.Call("ps_help_browse_external_url", as.character(url))
}

# @param rd_file Path to an `.Rd` file.
# @returns The result of converting that `.Rd` to HTML and concatenating to a
#   string.
#' @export
.ps.Rd2HTML <- function(rd_file, package = "") {
    package_root <- find_package_root(rd_file)
    if (!is.null(package_root) && !nzchar(package)) {
        package_desc <- package_info(package_root)
        package <- package_desc$Package %||% ""
    }

    path <- tempfile(fileext = ".html")
    on.exit(unlink(path), add = TRUE)

    # Write HTML to file (with support for links and dynamic requests)
    macros <- load_macros(package_root)
    tools::Rd2HTML(
        rd_file,
        out = path,
        package = package,
        macros = macros,
        dynamic = TRUE
    )

    # Make tweaks to the returned HTML
    lines <- readLines(path, warn = FALSE)

    lines <- sub(
        "R Documentation</td></tr></table>",
        "(preview) R Documentation</td></tr></table>",
        lines
    )

    # This condition is meant to detect the scenario where we are clearly working
    # inside the source of a specific in-development package, which will almost
    # always be true.
    if (!is.null(package_root) && nzchar(package)) {
        # `/dev-figure` causes this to be handled by preview_img() in ark's help proxy.
        lines <- gsub(
            'img src="figures/([^"]*)"',
            sprintf(
                'img src="dev-figure?file=%s/man/figures/\\1"',
                package_root
            ),
            lines
        )

        # Rewrite links to other help topics.
        lines <- vapply(lines, rewrite_help_links, "", package, package_root)
    }

    paste0(lines, collapse = "\n")
}

load_macros <- function(package_root) {
    if (
        is.null(package_root) ||
            !file.exists(file.path(package_root, "DESCRIPTION"))
    ) {
        path <- file.path(R.home("share"), "Rd/macros/system.Rd")
        tools::loadRdMacros(path)
    } else {
        tools::loadPkgRdMacros(package_root)
    }
}

# @param path The path to a file believed to be inside an R source package.
#   Currently only used when we expect a path like
#   {package-root}/man/some_topic.Rd. But you could imagine doing a more general
#   recursive walk upwards, if we ever need that.
# @returns Normalized path to package root or NULL if we don't seem to be in a
#   package.
find_package_root <- function(path) {
    maybe_package_root <- dirname(dirname(path))

    if (file.exists(file.path(maybe_package_root, "DESCRIPTION"))) {
        normalizePath(maybe_package_root)
    } else {
        NULL
    }
}

# @param path Normalized path to package root.
# @returns A list containing the metadata in DESCRIPTION.
package_info <- function(path) {
    stopifnot(is_string(path))

    desc <- file.path(path, "DESCRIPTION")
    if (!file.exists(desc)) {
        stop("No DESCRIPTION found")
    }

    desc_mat <- read.dcf(desc)
    as.list(desc_mat[1, ])
}

# @param line A single line of HTML in a rendered help topic.
# @param package The name of the in-development package.
# @param package_root The normalized path to the source of the in-development
#   package.
# @returns The input `line`, with its help links rewritten.
rewrite_help_links <- function(line, package, package_root) {
    # inspired by an official example for regmatches()
    # gregexec() returns overlapping ranges: the first match is the full match,
    #   then the sub-matches follow (pkg and topic, for us)
    # when we use the `regmatches<-` assignment form, we want to keep only the
    #   coordinates for the first, full match
    keep_first <- function(x) {
        if (!anyNA(x) && all(x > 0)) {
            ml <- attr(x, 'match.length')
            it <- attr(x, 'index.type')
            ub <- attr(x, 'useBytes')
            if (is.matrix(x)) {
                x <- x[1, , drop = FALSE]
            } else {
                x <- x[1]
            }
            if (is.matrix(ml)) {
                attr(x, 'match.length') <- ml[1, , drop = FALSE]
            } else {
                attr(x, 'match.length') <- ml[1]
            }
            attr(x, 'index.type') <- it
            attr(x, 'useBytes') <- ub
        }
        x
    }

    # Accomplishes two goals:
    # 1. Determine if topic belongs to the in-development package.
    # 2. If so, account for the scenario where our nominal `topic` is actually an
    #    alias and we need the actual topic name.
    dev_topic_find <- function(topic) {
        # It should be exceedingly rare, but if we somehow get here in the absence
        # of pkgload, all bets are off re: rewriting links.
        if (!.ps.is_installed("pkgload")) {
            return(NA_character_)
        }

        tf <- pkgload::dev_topic_find(topic, dev_packages = package)
        if (is.null(tf)) {
            NA_character_
        } else {
            tf$path
        }
    }

    # Incoming links look like this:
    # href="../../PACKAGE/help/TOPIC"
    #
    # For a topic known to be in this OTHER_PACKAGE, we rewrite as:
    # href="/library/OTHER_PACKAGE/help/TOPIC"
    #
    # For a topic in this in-development PACKAGE, we rewrite like:
    # href="/preview?file=/normalized/path/to/source/of/PACKAGE/man/TOPIC.Rd"
    #
    # When we know the topic is not in this in-development PACKAGE, but we don't
    # know which other package it belongs to, we rewrite as:
    # href="/library/PACKAGE/help/TOPIC"
    # This is obviously wrong, but this is how we delegate the problem of
    # resolving the package back to the R help server.

    # concrete incoming examples:
    #                        dev  a href="../../devhelp/help/blarg">
    #   installed, known package  a href="../../rlang/help/abort">
    # installed, unknown package  a href="../../devhelp/help/match">
    pattern <- 'a href="../../(?<pkg>[^/]*)/help/(?<topic>[^/]*)">'

    x <- gregexec(pattern, line, perl = TRUE)
    rm <- regmatches(line, x)[[1]]

    if (length(rm) == 0) {
        return(line)
    }

    match_data <- as.data.frame(t(rm))

    maybe_dev_rd_path <- vapply(match_data$topic, dev_topic_find, "")

    replacement <- ifelse(
        is.na(maybe_dev_rd_path),
        sprintf(
            'a href="/library/%s/help/%s">',
            match_data$pkg,
            match_data$topic
        ),
        sprintf('a href="/preview?file=%s">', maybe_dev_rd_path)
    )
    regmatches(line, lapply(x, keep_first)) <- list(as.matrix(replacement))

    # concrete outgoing examples:
    #                        dev  a href="/preview?file=/Users/jenny/rrr/devhelp/man/blarg.Rd">
    #   installed, known package  a href="/library/rlang/help/abort">
    # installed, unknown package  a href="/library/devhelp/help/match">

    line
}

#' Convert a help page to an Rd object.
#'
#' Ported from btw:::help_to_rd()
help_to_rd <- function(help_page) {
    if (inherits(help_page, "dev_topic")) {
        rd_path <- help_page$path
        return(tools::parse_Rd(rd_path))
    }

    help_path <- as.character(help_page)
    rd_name <- basename(help_path)
    rd_package <- basename(dirname(dirname(help_path)))
    tools::Rd_db(rd_package)[[paste0(rd_name, ".Rd")]]
}


#' Format a help page as Markdown.
#'
#' Ported from btw:::format_help_page_markdown()
format_help_page_markdown <- function(
    help_page,
    ...,
    to = "markdown_strict+pipe_tables+backtick_code_blocks"
) {
    rd_obj <- help_to_rd(help_page)
    tmp_rd_file <- tempfile(fileext = ".html")
    defer(unlink(tmp_rd_file))

    tools::Rd2HTML(rd_obj, out = tmp_rd_file)

    pandoc_convert(
        tmp_rd_file,
        to = to,
        ...
    )
}

#' Get the help topic and package from a help page.
#'
#' Ported from btw:::help_package_topic()
help_package_topic <- function(help_page) {
    if (inherits(help_page, "dev_topic")) {
        return(list(
            topic = help_page$topic,
            resolved = help_page$path,
            package = help_page$pkg
        ))
    }

    # help() mainly returns a path to the un-aliased help topic
    # help("promise"): .../library/promises/help/promise
    # help("mutate_if", "dplyr"): .../library/dplyr/help/mutate_all
    topic <- attr(help_page, "topic", exact = TRUE)

    help_path <- as.character(help_page)

    # In the case where there are multiple matches, sort them so that the
    # raised error is deterministic
    package <- basename(dirname(dirname(help_path)))
    sort_indices <- order(package)

    list(
        topic = rep(topic, length(help_path)),
        resolved = basename(help_path)[sort_indices],
        package = if (length(package)) package[sort_indices]
    )
}
