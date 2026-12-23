#
# suspend.R
#
# Copyright (C) 2026 Posit Software, PBC. All rights reserved.
#
#

# Saving the global environment to a suspend directory, and restoring it
# lazily. The Rust side (`suspend/save.rs`, `suspend/restore.rs`) drives
# these functions one object at a time.
#
# Layout of the directory:
#
# - `objects/<key>.rds`: one per group of global bindings sharing a value.
# - `envs.rdb`: every environment reached from the objects, and every
#   environment the user attached to the search path, one record each.
# - `index.rds`: what `suspend_prepare()` needs: objects, environment
#   offsets in `envs.rdb`, aliases.
# - `carried/<store>/`: objects that failed to restore from an earlier
#   directory, linked with their `envs.rdb`, and their `store.rds`
#   (environment offsets, key prefix).
# - `state.rds`: process state (working directory, options, ...).
# - `manifest.json`, `variables.json`: written by the Rust side.
#
# Objects are serialized with a refhook. Environments are written once, by
# key, as their contents, so objects sharing an environment still share it
# after restore. Namespaces and package environments are written by name by
# R itself; other search path environments are written by name here, and the
# ones the user attached are restored with their contents. A large global
# object found inside a list of another global object is written as a
# reference to it, through a sentinel environment.

suspend_env <- new.env(parent = emptyenv())

# Called once startup is complete: profiles have run and Ark has set its
# options. A suspend saves what changed since.
initialize_suspend <- function() {
    suspend_env$startup_envvars <- Sys.getenv()
    suspend_env$startup_options <- options()
    suspend_env$startup_search <- search()
    suspend_env$startup_namespaces <- loadedNamespaces()
}

# Options the frontend sets in each session
suspend_frontend_options <- c("width")

suspend_address <- function(x) {
    .ps.Call("ps_suspend_address", x)
}

# Saving ------------------------------------------------------------------

# Collects the global bindings to save, grouped by value. Pending bindings
# from an earlier restore are loaded here; those that fail to load are
# carried over as failed, in `carried`. Other bindings that can't be read are
# in `failed`.
suspend_save_begin <- function(dir, compress) {
    st <- new.env(parent = emptyenv())
    st$dir <- dir
    st$compress <- compress
    st$ns <- environment(suspend_save_begin)

    st$env_keys <- new.env(hash = TRUE, parent = emptyenv())
    st$env_queue <- new.env(hash = TRUE, parent = emptyenv())
    st$n_envs <- 0L
    st$env_done <- 0L
    st$env_written <- 0L
    st$env_deferred <- new.env(hash = TRUE, parent = emptyenv())
    st$defer_at <- 0L
    st$defer_flags <- 0L
    st$env_index <- list()

    st$search <- new.env(hash = TRUE, parent = emptyenv())
    for (i in seq_along(search())[-1]) {
        env <- as.environment(i)
        name <- search()[[i]]
        if (!startsWith(name, "package:")) {
            assign(suspend_address(env), name, envir = st$search)
        }
    }

    # Environments the user attached are saved with their contents. Ark's
    # own `tools:` environments exist in every process.
    st$attached <- list()
    for (name in setdiff(search(), suspend_env$startup_search)) {
        if (startsWith(name, "package:") || startsWith(name, "tools:")) {
            next
        }
        st$n_envs <- st$n_envs + 1L
        key <- paste0("e", st$n_envs)
        assign(key, as.environment(name), envir = st$env_queue)
        st$attached[[name]] <- key
    }

    st$harmless <- new.env(hash = TRUE, parent = emptyenv())
    # The `versionKey` of every S4 class
    st$prototype_ptr <- if (isNamespaceLoaded("methods")) {
        methods:::.newExternalptr()
    }
    st$flags <- new.env(hash = TRUE, parent = emptyenv())
    st$edge_from <- character(1024)
    st$edge_to <- character(1024)
    st$n_edges <- 0L
    st$current <- NULL
    st$hook <- function(x) suspend_save_hook(st, x)

    st$by_addr <- new.env(hash = TRUE, parent = emptyenv())
    st$keys <- character()
    st$names <- list()
    st$values <- list()
    st$active <- logical()
    st$bytes <- numeric()
    st$failed <- list()
    st$carried <- list()
    st$errors <- list()

    global <- globalenv()
    names <- sort(ls(global, all.names = TRUE))
    names <- setdiff(names, ".Random.seed")

    for (name in names) {
        if (bindingIsActive(name, global)) {
            suspend_add_object(
                st,
                name,
                activeBindingFunction(name, global),
                TRUE
            )
            next
        }

        key <- suspend_failed_key(name)
        if (is.null(key)) {
            # Not told apart by class: the value itself can be an error
            err <- tryCatch(
                {
                    value <- get(name, envir = global, inherits = FALSE)
                    NULL
                },
                error = identity
            )
            if (!is.null(err)) {
                key <- suspend_failed_key(name)
                if (is.null(key)) {
                    st$failed[[name]] <- conditionMessage(err)
                    next
                }
            }
        }
        if (!is.null(key)) {
            st$carried[[key]] <- c(st$carried[[key]], name)
            next
        }

        addr <- suspend_address(value)
        i <- st$by_addr[[addr]]
        if (!is.null(i)) {
            st$names[[i]] <- c(st$names[[i]], name)
            next
        }

        suspend_add_object(st, name, value, FALSE)
        assign(addr, length(st$keys), envir = st$by_addr)
    }

    # Stand-ins for global objects found inside other objects
    st$sentinels <- lapply(st$active, function(active) {
        if (!active) new.env(parent = emptyenv())
    })
    st$sentinel_keys <- new.env(hash = TRUE, parent = emptyenv())
    for (i in which(!st$active)) {
        assign(
            suspend_address(st$sentinels[[i]]),
            st$keys[[i]],
            envir = st$sentinel_keys
        )
    }

    dir.create(file.path(dir, "objects"), mode = "0700")
    st
}

# The key of the failed restored object bound to `name`, or `NULL`
suspend_failed_key <- function(name) {
    rst <- suspend_env$restore
    if (is.null(rst)) {
        return(NULL)
    }
    key <- .ps.Call("ps_suspend_pending_key", globalenv(), name)
    if (is.null(key) || !exists(key, envir = rst$failed, inherits = FALSE)) {
        return(NULL)
    }
    key
}

suspend_add_object <- function(st, name, value, active) {
    i <- length(st$keys) + 1L
    st$keys[[i]] <- sprintf("o%d", i)
    st$names[[i]] <- name
    st$values[i] <- list(value)
    st$active[[i]] <- active
    st$bytes[[i]] <- 0
}

suspend_save_object <- function(st, i) {
    key <- st$keys[[i]]
    st$current <- key
    path <- file.path(st$dir, "objects", paste0(key, ".rds"))

    value <- st$values[[i]]
    # Also when closed, like the check before a suspend
    if (inherits(value, "connection")) {
        st$flags[[key]] <- "externalptr"
    }
    if (!st$active[[i]]) {
        value <- suspend_share(st, value)
    }
    st$bytes[[i]] <- suspend_muffle_package_warnings(
        .ps.Call(
            "ps_suspend_write_file",
            path,
            value,
            st$hook,
            st$compress
        )
    )
    st$bytes[[i]]
}

# `x` with the large global objects inside its lists replaced by their
# sentinels, and without the pointers of readr and httr
suspend_share <- function(st, x) {
    .ps.Call("ps_suspend_share", x, st$values, st$sentinels, 65536L)
}

# Excludes object `i`, which could not be written
suspend_save_failed <- function(st, i, message) {
    key <- st$keys[[i]]
    unlink(file.path(st$dir, "objects", paste0(key, ".rds")))
    st$errors[[key]] <- message
}

# Writes up to `n` queued environments to the bundle. One that can't be
# written excludes only the objects that reach it. Returns `TRUE` once the
# queue is empty.
suspend_save_envs <- function(st, n) {
    while (n > 0L) {
        if (st$env_done >= st$n_envs && !suspend_requeue_envs(st)) {
            return(TRUE)
        }
        suspend_defer_envs(st)

        st$env_done <- st$env_done + 1L
        key <- paste0("e", st$env_done)
        env <- st$env_queue[[key]]
        if (is.null(env)) {
            next
        }
        n <- n - 1L
        st$env_written <- st$env_written + 1L
        st$current <- key

        tryCatch(
            st$env_index[[key]] <- suspend_write_env(st, key, env),
            error = function(err) st$errors[[key]] <- conditionMessage(err)
        )
        rm(list = key, envir = st$env_queue)
    }

    FALSE
}

# Sets aside the queued environments that only objects to be skipped reach.
# Runs when there are new flags, and the number of environments written has
# doubled since the last time, to bound the cost of following all edges.
suspend_defer_envs <- function(st) {
    flags <- length(st$flags) + length(st$errors)
    if (flags == st$defer_flags || st$env_written < st$defer_at) {
        return()
    }
    st$defer_flags <- flags
    st$defer_at <- 2L * st$env_written

    queued <- ls(st$env_queue)
    suspend_move(
        setdiff(queued, suspend_needed(st)),
        st$env_queue,
        st$env_deferred
    )
}

# Queues again the deferred environments that an object to be saved turned
# out to reach. Returns whether there were any.
suspend_requeue_envs <- function(st) {
    deferred <- ls(st$env_deferred)
    if (!length(deferred)) {
        return(FALSE)
    }
    keys <- intersect(deferred, suspend_needed(st))
    suspend_move(keys, st$env_deferred, st$env_queue)
    st$env_done <- 0L
    length(keys) > 0L
}

suspend_move <- function(keys, from, to) {
    for (key in keys) {
        assign(key, from[[key]], envir = to)
    }
    rm(list = keys, envir = from)
}

# What the objects not flagged so far, and the attached environments, reach
suspend_needed <- function(st) {
    n <- seq_len(st$n_edges)
    suspend_reachable(
        c(setdiff(st$keys, names(suspend_flagged(st))), unlist(st$attached)),
        split(st$edge_to[n], st$edge_from[n])
    )
}

suspend_write_env <- function(st, key, env) {
    contents <- suspend_env_contents(st, env)
    # The parent of an attached environment is the search path
    if (key %in% st$attached) {
        contents["enclos"] <- list(NULL)
    }
    suspend_muffle_package_warnings(
        .ps.Call("ps_suspend_write_record", contents, st$hook)
    )
}

# The contents of `env`, not `env` itself, which the hook would turn into a
# reference to itself. Promises stay unforced, except the pending ones of an
# earlier restore, whose keys are not those of this save. A pending one that
# fails to load is dropped. Large values that are also global objects (a data
# frame captured by a model's formula environment) are stored as a reference
# to that object.
suspend_env_contents <- function(st, env) {
    vars <- ls(env, all.names = TRUE, sorted = FALSE)
    is_active <- vapply(vars, bindingIsActive, logical(1), env = env)
    bindings <- .ps.Call(
        "ps_suspend_forced_values",
        .Internal(getVarsFromFrame(vars[!is_active], env, FALSE))
    )

    ptr <- suspend_revived_pointer(env, bindings)
    if (!is.null(ptr)) {
        assign(suspend_address(ptr), TRUE, envir = st$harmless)
    }

    aliases <- list()
    for (name in names(bindings)) {
        # Not bound to a variable first, which would force a promise, and fail
        # for a missing argument, which is a symbol
        type <- typeof(bindings[[name]])
        if (type == "symbol") {
            next
        }
        if (type == "promise") {
            if (is.null(.ps.Call("ps_suspend_pending_key", env, name))) {
                next
            }
            err <- tryCatch(
                {
                    value <- get(name, envir = env)
                    NULL
                },
                error = identity
            )
            if (!is.null(err)) {
                bindings[[name]] <- NULL
                next
            }
            bindings[name] <- list(value)
        }
        value <- bindings[[name]]
        i <- st$by_addr[[suspend_address(value)]]
        if (!is.null(i) && obj_size(value) >= 65536) {
            key <- st$keys[[i]]
            aliases[[name]] <- key
            suspend_add_edge(st, st$current, key)
        } else if (typeof(value) %in% c("list", "S4")) {
            bindings[[name]] <- suspend_share(st, value)
        }
    }
    bindings[names(aliases)] <- NULL

    list(
        bindings = bindings,
        aliases = aliases,
        active_names = vars[is_active],
        active = lapply(vars[is_active], activeBindingFunction, env = env),
        enclos = parent.env(env),
        attributes = attributes(env),
        locked = environmentIsLocked(env),
        locked_bindings = vars[vapply(
            vars,
            bindingIsLocked,
            logical(1),
            env = env
        )]
    )
}

# The external pointer in `env` that its package creates again when it finds
# it null, or `NULL`. fastmap's is a cache of its keys, also inside cachem,
# memoise and shiny objects. igraph's is a cache of the graph.
suspend_revived_pointer <- function(env, bindings) {
    name <- if (
        "key_idx_map" %in%
            names(bindings) &&
            identical(environmentName(parent.env(env)), "fastmap")
    ) {
        "key_idx_map"
    } else if (all(c("igraph", "myid") %in% names(bindings))) {
        "igraph"
    }
    if (!is.null(name) && typeof(bindings[[name]]) == "externalptr") {
        bindings[[name]]
    }
}

# Whether `id`, the pointer that identifies a connection, is of a closed one
suspend_connection_closed <- function(id) {
    for (i in getAllConnections()) {
        if (identical(attr(getConnection(i), "conn_id"), id)) {
            return(FALSE)
        }
    }
    TRUE
}

suspend_save_hook <- function(st, x) {
    if (is.environment(x)) {
        key <- st$sentinel_keys[[suspend_address(x)]]
        if (!is.null(key)) {
            suspend_add_edge(st, st$current, key)
            return(paste0("obj:", key))
        }
        return(suspend_env_key(st, x))
    }

    # An external pointer or a weak reference
    info <- .ps.Call("ps_suspend_extptr_info", x)
    if (!is.null(info)) {
        if (identical(x, st$prototype_ptr)) {
            return(NULL)
        }
        if (info[[1]]) {
            for (inner in info[[2]]) {
                assign(suspend_address(inner), TRUE, envir = st$harmless)
            }
            return(NULL)
        }
        if (exists(suspend_address(x), envir = st$harmless, inherits = FALSE)) {
            return(NULL)
        }
        if (
            identical(info[[3]], quote(connection)) &&
                suspend_connection_closed(x)
        ) {
            return(NULL)
        }
    }

    st$flags[[st$current]] <- union(st$flags[[st$current]], typeof(x))
    NULL
}

suspend_env_key <- function(st, env) {
    if (identical(env, st$ns)) {
        return("ark:positron")
    }

    addr <- suspend_address(env)
    name <- st$search[[addr]]
    if (!is.null(name)) {
        return(paste0("search:", name))
    }

    key <- st$env_keys[[addr]]
    if (is.null(key)) {
        st$n_envs <- st$n_envs + 1L
        key <- paste0("e", st$n_envs)
        assign(addr, key, envir = st$env_keys)
        assign(key, env, envir = st$env_queue)
    }
    suspend_add_edge(st, st$current, key)
    key
}

suspend_add_edge <- function(st, from, to) {
    n <- st$n_edges + 1L
    if (n > length(st$edge_from)) {
        length(st$edge_from) <- 2L * length(st$edge_from)
        length(st$edge_to) <- 2L * length(st$edge_to)
    }
    st$edge_from[[n]] <- from
    st$edge_to[[n]] <- to
    st$n_edges <- n
}

# Serializing a reference to a `package:` environment warns that the package
# "may not be available when loading".
suspend_muffle_package_warnings <- function(expr) {
    withCallingHandlers(expr, warning = function(cnd) {
        if (grepl("may not be available when loading", conditionMessage(cnd))) {
            invokeRestart("muffleWarning")
        }
    })
}

# Finds unserializable objects, removes their files, and writes the index
# and process state. Returns the saved objects and the skipped ones.
suspend_save_finish <- function(st) {
    flagged <- suspend_flagged(st)

    skipped <- list()
    keep <- rep(TRUE, length(st$keys))
    for (i in seq_along(st$keys)) {
        key <- st$keys[[i]]
        types <- flagged[[key]]
        error <- st$errors[[key]]
        if (is.null(types) && is.null(error)) {
            next
        }
        keep[[i]] <- FALSE
        unlink(file.path(st$dir, "objects", paste0(key, ".rds")))
        reason <- if (is.null(error)) {
            suspend_skip_reason(st$values[[i]], types)
        } else {
            error
        }
        for (name in st$names[[i]]) {
            skipped[[length(skipped) + 1L]] <- list(
                name = name,
                type = class(st$values[[i]])[[1]],
                reason = reason
            )
        }
    }
    for (name in names(st$attached)) {
        if ("unsaved" %in% flagged[[st$attached[[name]]]]) {
            st$attached[[name]] <- NULL
            skipped[[length(skipped) + 1L]] <- list(
                name = name,
                type = "environment",
                reason = suspend_skip_reason(NULL, "unsaved")
            )
        }
    }
    for (name in names(st$failed)) {
        skipped[[length(skipped) + 1L]] <- list(
            name = name,
            type = "unknown",
            reason = paste("Could not be read:", st$failed[[name]])
        )
    }

    # Objects that loading an object loads too
    n <- st$n_edges
    from <- st$edge_from[seq_len(n)]
    to <- st$edge_to[seq_len(n)]
    edges <- split(to, from)

    # References to objects from what is restored: the kept objects and the
    # environments they and the attached environments reach. Each one is
    # forced once.
    reachable <- suspend_reachable(
        c(st$keys[keep], unlist(st$attached)),
        edges
    )
    env_refs <- table(to[startsWith(to, "o") & from %in% reachable])

    objects <- lapply(which(keep), function(i) {
        key <- st$keys[[i]]
        deps <- as.character(unique(edges[[key]]))
        list(
            key = key,
            names = st$names[[i]],
            bytes = st$bytes[[i]],
            active = st$active[[i]],
            env_refs = if (is.na(env_refs[key])) 0L else env_refs[[key]],
            deps = as.list(deps[startsWith(deps, "o")])
        )
    })
    objects <- c(objects, suspend_save_carried(st))

    index <- list(
        compress = st$compress,
        objects = objects,
        env_index = st$env_index,
        attached = st$attached
    )
    suspend_write_plain(file.path(st$dir, "index.rds"), index)
    suspend_write_plain(file.path(st$dir, "state.rds"), suspend_process_state())

    for (i in seq_along(objects)) {
        objects[[i]]$names <- as.list(objects[[i]]$names)
    }
    list(objects = objects, skipped = skipped)
}

# Links the files of failed objects into `carried/`, one store per store
# they came from, so they can still be retried
suspend_save_carried <- function(st) {
    rst <- suspend_env$restore
    new_stores <- new.env(hash = TRUE, parent = emptyenv())
    objects <- list()

    for (key in names(st$carried)) {
        store <- rst$stores[[rst$store_of[[key]]]]
        name <- new_stores[[store$dir]]
        if (is.null(name)) {
            id <- sprintf("s%d", length(new_stores) + 1L)
            name <- file.path("carried", id)
            dir <- file.path(st$dir, name)
            dir.create(
                file.path(dir, "objects"),
                recursive = TRUE,
                mode = "0700"
            )
            suspend_link(
                file.path(store$dir, "envs.rdb"),
                file.path(dir, "envs.rdb")
            )
            info <- list(
                compress = store$compress,
                env_index = as.list(store$env_index),
                prefix = paste0(id, "_", store$prefix)
            )
            suspend_write_plain(file.path(dir, "store.rds"), info)
            assign(store$dir, name, envir = new_stores)
        }

        new_key <- paste0(basename(name), "_", key)
        path <- file.path(st$dir, name, "objects", paste0(new_key, ".rds"))
        suspend_link(file.path(store$dir, "objects", paste0(key, ".rds")), path)
        objects[[length(objects) + 1L]] <- list(
            key = new_key,
            names = st$carried[[key]],
            bytes = file.size(path),
            active = FALSE,
            env_refs = 0L,
            store = name,
            error = rst$failed[[key]]
        )
    }

    objects
}

suspend_link <- function(from, to) {
    if (suppressWarnings(file.link(from, to))) {
        return()
    }
    if (!file.copy(from, to)) {
        stop(sprintf("Can't copy `%s`", from))
    }
}

# Every object and environment that reaches a pointer, or an object or
# environment that could not be written, directly or through environments
suspend_flagged <- function(st) {
    flagged <- as.list(st$flags)
    for (key in names(st$errors)) {
        flagged[[key]] <- "unsaved"
    }
    if (!length(flagged)) {
        return(flagged)
    }

    n <- st$n_edges
    parents <- split(st$edge_from[seq_len(n)], st$edge_to[seq_len(n)])

    queue <- names(flagged)
    while (length(queue)) {
        node <- queue[[1]]
        queue <- queue[-1]
        for (parent in parents[[node]]) {
            types <- union(flagged[[parent]], flagged[[node]])
            if (!identical(types, flagged[[parent]])) {
                flagged[[parent]] <- types
                queue <- c(queue, parent)
            }
        }
    }

    flagged
}

# The keys reached from `roots` along `edges`
suspend_reachable <- function(roots, edges) {
    seen <- new.env(hash = TRUE, parent = emptyenv())
    queue <- roots
    while (length(queue)) {
        node <- queue[[1]]
        queue <- queue[-1]
        if (exists(node, envir = seen, inherits = FALSE)) {
            next
        }
        assign(node, TRUE, envir = seen)
        queue <- c(queue, edges[[node]])
    }
    ls(seen, all.names = TRUE)
}

suspend_skip_reason <- function(x, types) {
    if (inherits(x, "connection")) {
        return("Connections cannot be saved")
    }
    if (inherits(x, "DBIConnection")) {
        return("Database connections cannot be saved")
    }
    if ("externalptr" %in% types) {
        return("Contains an external pointer, which cannot be saved")
    }
    if ("weakref" %in% types) {
        return("Contains a weak reference, which cannot be saved")
    }
    "Refers to an object that could not be saved"
}

suspend_write_plain <- function(path, value) {
    .ps.Call("ps_suspend_write_file", path, value, NULL, FALSE)
}

suspend_process_state <- function() {
    envvars <- Sys.getenv()
    startup <- suspend_env$startup_envvars
    changed <- names(envvars)[
        is.na(startup[names(envvars)]) | startup[names(envvars)] != envvars
    ]
    removed <- setdiff(names(startup), names(envvars))

    opts <- options()
    startup_opts <- suspend_env$startup_options
    changed_opts <- names(opts)[vapply(
        names(opts),
        function(name) !identical(opts[[name]], startup_opts[[name]]),
        logical(1)
    )]
    changed_opts <- setdiff(changed_opts, suspend_frontend_options)
    plain <- vapply(opts[changed_opts], suspend_is_plain, logical(1))

    attached <- setdiff(search(), suspend_env$startup_search)
    namespaces <- setdiff(
        loadedNamespaces(),
        c(suspend_env$startup_namespaces, sub("^package:", "", attached))
    )

    list(
        r_version = as.character(getRversion()),
        wd = getwd(),
        envvars = as.list(envvars[changed]),
        removed_envvars = removed,
        options = opts[changed_opts[plain]],
        serialized_options = suspend_serialize_options(
            opts[changed_opts[!plain]]
        ),
        removed_options = setdiff(names(startup_opts), names(opts)),
        lib_paths = .libPaths(),
        namespaces = vapply(
            namespaces,
            function(ns) dirname(getNamespaceInfo(ns, "path")),
            character(1)
        ),
        attached = attached,
        rng_kind = RNGkind(),
        seed = get0(".Random.seed", envir = globalenv(), inherits = FALSE)
    )
}

# Plots ------------------------------------------------------------------

suspend_save_plot <- function(id, path) {
    suspend_write_plain(path, get_recording(id))
}

suspend_restore_plot <- function(id, path) {
    recording <- .ps.Call("ps_suspend_read", path, NULL, NULL, FALSE)
    # Serialization cleared the recording's native symbols. Without a process
    # ID, `replayPlot()` looks them up again, also in the process that saved
    # it.
    attr(recording, "pid") <- NULL
    add_recording(id, recording)
}

suspend_is_plain <- function(x) {
    if (is.list(x) && !is.object(x)) {
        return(all(vapply(x, suspend_is_plain, logical(1))))
    }
    is.null(x) || is.atomic(x)
}

# Serializes each option on its own, so one that can't be read back doesn't
# stop the others. Options that hold external pointers or weak references,
# or Ark's own environments, are dropped: they would not work in a new
# process.
suspend_serialize_options <- function(opts) {
    ark_envs <- list(
        environment(suspend_serialize_options),
        rstudio_ns(),
        as.environment("tools:positron"),
        as.environment("tools:rstudio")
    )
    out <- list()
    for (name in names(opts)) {
        ok <- TRUE
        hook <- function(x) {
            if (is.environment(x)) {
                for (env in ark_envs) {
                    if (identical(x, env)) {
                        ok <<- FALSE
                    }
                }
            } else {
                info <- .ps.Call("ps_suspend_extptr_info", x)
                if (is.null(info) || !info[[1]]) {
                    ok <<- FALSE
                }
            }
            NULL
        }
        bytes <- tryCatch(
            serialize(opts[[name]], NULL, refhook = hook),
            error = function(err) NULL
        )
        if (ok && !is.null(bytes)) {
            out[[name]] <- bytes
        }
    }
    out
}

# Restoring ---------------------------------------------------------------

# Restores process state and binds a promise for every saved object. Returns
# warnings for the reply.
suspend_prepare <- function(dir) {
    index <- readRDS(file.path(dir, "index.rds"))
    state <- readRDS(file.path(dir, "state.rds"))

    st <- new.env(parent = emptyenv())
    st$dir <- dir
    st$stores <- new.env(hash = TRUE, parent = emptyenv())
    st$store_of <- new.env(hash = TRUE, parent = emptyenv())
    suspend_add_store(st, ".", index)
    st$memo <- new.env(hash = TRUE, parent = emptyenv())
    st$counts <- new.env(hash = TRUE, parent = emptyenv())
    st$names <- new.env(hash = TRUE, parent = emptyenv())
    st$failed <- new.env(hash = TRUE, parent = emptyenv())
    suspend_env$restore <- st

    warnings <- suspend_restore_process(state, st, index$attached)
    warnings <- c(warnings, suspend_fill_attached(st, index$attached))

    for (object in index$objects) {
        key <- object$key
        assign(key, object$names, envir = st$names)
        store <- if (is.null(object$store)) "." else object$store
        if (!exists(store, envir = st$stores, inherits = FALSE)) {
            info <- readRDS(file.path(dir, store, "store.rds"))
            suspend_add_store(st, store, info)
        }
        assign(key, store, envir = st$store_of)

        if (object$active) {
            value <- tryCatch(
                suspend_read_object(st, key),
                error = function(err) err
            )
            if (inherits(value, "error")) {
                warnings <- c(
                    warnings,
                    sprintf(
                        "Can't restore active binding `%s`: %s",
                        object$names[[1]],
                        conditionMessage(value)
                    )
                )
                next
            }
            for (name in object$names) {
                makeActiveBinding(name, value, globalenv())
            }
            next
        }

        assign(key, object$env_refs, envir = st$counts)

        if (!is.null(object$error)) {
            assign(key, object$error, envir = st$failed)
            for (name in object$names) {
                suspend_bind_failed(name, key)
            }
            next
        }
        for (name in object$names) {
            suspend_bind_fetch(name, key, globalenv())
        }
    }

    c(warnings, suspend_activate_methods())
}

# S4 methods defined in the global environment are found only once they are
# in the tables of their generics. Must come before any dispatch on the
# restored classes, which would cache another method.
suspend_activate_methods <- function() {
    if (!any(startsWith(ls(globalenv(), all.names = TRUE), ".__T__"))) {
        return(character())
    }
    tryCatch(
        {
            methods::cacheMetaData(globalenv(), TRUE)
            character()
        },
        error = function(err) {
            sprintf("Can't restore S4 methods: %s", conditionMessage(err))
        }
    )
}

# A set of object files with their own `envs.rdb`. `info` has the
# environment offsets, and the prefix that maps the keys of aliases in
# `envs.rdb` to keys of the manifest.
suspend_add_store <- function(st, name, info) {
    store <- new.env(parent = emptyenv())
    store$dir <- if (name == ".") st$dir else file.path(st$dir, name)
    store$compress <- info$compress
    store$prefix <- if (is.null(info$prefix)) "" else info$prefix
    store$env_index <- list2env(
        info$env_index,
        hash = TRUE,
        parent = emptyenv()
    )
    store$envs <- new.env(hash = TRUE, parent = emptyenv())
    store$hook <- function(key) suspend_load_env(store, key)
    assign(name, store, envir = st$stores)
}

# Bindings outside the global environment are aliases: references from
# saved environments, counted in `st$counts`
suspend_bind_fetch <- function(name, key, env) {
    alias <- !identical(env, globalenv())
    eval(bquote(delayedAssign(
        .(name),
        .ps.suspend_fetch(.(key), .(alias)),
        eval.env = .(environment(suspend_bind_fetch)),
        assign.env = .(env)
    )))
}

suspend_bind_failed <- function(name, key) {
    eval(bquote(delayedAssign(
        .(name),
        .ps.suspend_failed(.(key)),
        eval.env = .(environment(suspend_bind_failed)),
        assign.env = globalenv()
    )))
}

suspend_restore_process <- function(state, st, attached) {
    warnings <- character()

    # Packages built for another R minor version can crash the process, so
    # the library paths and packages are not restored
    compatible <- suspend_same_minor(state$r_version, getRversion())
    if (!compatible) {
        warnings <- c(
            warnings,
            sprintf(
                "Session was suspended with R %s and is restored with R %s; packages and library paths were not restored",
                state$r_version,
                getRversion()
            )
        )
    }

    if (!is.null(state$wd)) {
        tryCatch(setwd(state$wd), error = function(err) {
            warnings <<- c(
                warnings,
                sprintf(
                    "Can't restore working directory: %s",
                    conditionMessage(err)
                )
            )
        })
    }
    if (length(state$envvars)) {
        do.call(Sys.setenv, state$envvars)
    }
    if (length(state$removed_envvars)) {
        Sys.unsetenv(state$removed_envvars)
    }
    if (compatible) {
        .libPaths(state$lib_paths)
    }
    options(state$options)
    for (name in names(state$serialized_options)) {
        value <- tryCatch(
            unserialize(state$serialized_options[[name]]),
            error = function(err) err
        )
        if (inherits(value, "error")) {
            warnings <- c(
                warnings,
                sprintf(
                    "Can't restore option `%s`: %s",
                    name,
                    conditionMessage(value)
                )
            )
            next
        }
        options(stats::setNames(list(value), name))
    }
    if (length(state$removed_options)) {
        options(stats::setNames(
            vector("list", length(state$removed_options)),
            state$removed_options
        ))
    }

    if (compatible) {
        for (ns in names(state$namespaces)) {
            lib <- c(state$namespaces[[ns]], .libPaths())
            ok <- suspend_load_quietly(loadNamespace(ns, lib.loc = lib))
            if (is.null(ok)) {
                warnings <- c(
                    warnings,
                    sprintf(
                        "Package '%s' could not be loaded; objects that need it may fail to load",
                        ns
                    )
                )
            }
        }
    }

    # Attach in reverse so the search path order matches. Saved
    # environments are attached empty, and filled once all are attached.
    st$reattached <- character()
    for (entry in rev(state$attached)) {
        if (!startsWith(entry, "package:")) {
            if (!is.null(attached[[entry]]) && !entry %in% search()) {
                attach(NULL, name = entry, warn.conflicts = FALSE)
                st$reattached <- c(st$reattached, entry)
            }
            next
        }
        if (!compatible) {
            next
        }
        pkg <- sub("^package:", "", entry)
        ok <- suspend_load_quietly(library(pkg, character.only = TRUE))
        if (is.null(ok)) {
            warnings <- c(
                warnings,
                sprintf(
                    "Package '%s' could not be attached; objects that need it may fail to load",
                    pkg
                )
            )
        }
    }

    if (!is.null(state$rng_kind)) {
        do.call(RNGkind, as.list(state$rng_kind))
    }
    if (!is.null(state$seed)) {
        assign(".Random.seed", state$seed, envir = globalenv())
    }

    warnings
}

# The value of `expr`, which loads a package, or `NULL` if that fails. The
# user saw its messages and warnings before the suspend.
suspend_load_quietly <- function(expr) {
    suppressWarnings(suppressPackageStartupMessages(
        tryCatch(expr, error = function(err) NULL)
    ))
}

suspend_same_minor <- function(saved, current) {
    saved <- unclass(package_version(saved))[[1]]
    current <- unclass(package_version(current))[[1]]
    identical(saved[1:2], current[1:2])
}

# Fills the environments `suspend_restore_process()` attached. One that
# can't be filled is detached, so objects that need it fail to restore.
suspend_fill_attached <- function(st, attached) {
    store <- st$stores[["."]]
    warnings <- character()
    for (name in st$reattached) {
        result <- tryCatch(
            suspend_fill_env(store, attached[[name]], as.environment(name)),
            error = function(err) err
        )
        if (inherits(result, "error")) {
            detach(name, character.only = TRUE)
            warnings <- c(
                warnings,
                sprintf(
                    "Can't restore attached `%s`: %s",
                    name,
                    conditionMessage(result)
                )
            )
        }
    }
    warnings
}

# The promise code of a pending binding. Loads the object, reports progress,
# and binds the value to the object's other names.
.ps.suspend_fetch <- function(key, alias = FALSE) {
    st <- suspend_env$restore
    if (exists(key, envir = st$memo, inherits = FALSE)) {
        return(suspend_take_memo(st, key))
    }

    .ps.Call("ps_suspend_restore_event", key, "loading", NULL)

    value <- tryCatch(suspend_read_object(st, key), error = function(err) {
        suspend_mark_failed(st, key, conditionMessage(err))
    })

    # Aliases and environment references share the value
    for (name in st$names[[key]]) {
        if (
            identical(
                .ps.Call("ps_suspend_pending_key", globalenv(), name),
                key
            )
        ) {
            assign(name, value, envir = globalenv())
        }
    }
    # Kept for the aliases still to be forced
    n <- st$counts[[key]] - alias
    assign(key, n, envir = st$counts)
    if (n > 0L) {
        assign(key, value, envir = st$memo)
    }

    .ps.Call("ps_suspend_restore_event", key, "loaded", NULL)
    value
}

.ps.suspend_failed <- function(key) {
    st <- suspend_env$restore
    stop(st$failed[[key]], call. = FALSE)
}

suspend_take_memo <- function(st, key) {
    value <- st$memo[[key]]
    n <- st$counts[[key]] - 1L
    assign(key, n, envir = st$counts)
    if (n <= 0L) {
        rm(list = key, envir = st$memo)
    }
    value
}

suspend_mark_failed <- function(st, key, message) {
    names <- st$names[[key]]
    message <- sprintf("Can't restore `%s`: %s", c(names, key)[[1]], message)
    assign(key, message, envir = st$failed)

    for (name in names) {
        if (
            identical(
                .ps.Call("ps_suspend_pending_key", globalenv(), name),
                key
            )
        ) {
            suspend_bind_failed(name, key)
        }
    }

    .ps.Call("ps_suspend_restore_event", key, "failed", message)
    stop(message, call. = FALSE)
}

suspend_read_object <- function(st, key) {
    # Aliases in a carried store can refer to objects that weren't carried
    if (!exists(key, envir = st$store_of, inherits = FALSE)) {
        stop("The value was not saved.", call. = FALSE)
    }
    store <- st$stores[[st$store_of[[key]]]]
    path <- file.path(store$dir, "objects", paste0(key, ".rds"))
    .ps.Call("ps_suspend_read", path, NULL, store$hook, store$compress)
}

# Called by `unserialize()` for every environment reference
suspend_load_env <- function(store, key) {
    if (identical(key, "ark:positron")) {
        return(environment(suspend_load_env))
    }
    if (startsWith(key, "obj:")) {
        key <- paste0(store$prefix, sub("^obj:", "", key))
        return(.ps.suspend_fetch(key, TRUE))
    }
    if (startsWith(key, "search:")) {
        name <- sub("^search:", "", key)
        if (!name %in% search()) {
            stop(
                sprintf(
                    "It needs `%s` on the search path, which is not attached.",
                    name
                ),
                call. = FALSE
            )
        }
        return(as.environment(name))
    }

    env <- store$envs[[key]]
    if (!is.null(env)) {
        return(env)
    }

    # Register before filling so cycles resolve. A failed load unregisters,
    # so a retry starts clean.
    env <- new.env(hash = TRUE)
    assign(key, env, envir = store$envs)
    ok <- FALSE
    on.exit(if (!ok) rm(list = key, envir = store$envs))
    suspend_fill_env(store, key, env)
    ok <- TRUE
    env
}

suspend_fill_env <- function(store, key, env) {
    path <- file.path(store$dir, "envs.rdb")
    contents <- .ps.Call(
        "ps_suspend_read",
        path,
        store$env_index[[key]],
        store$hook,
        store$compress
    )

    list2env(contents$bindings, envir = env)
    for (name in names(contents$aliases)) {
        suspend_bind_fetch(
            name,
            paste0(store$prefix, contents$aliases[[name]]),
            env
        )
    }
    for (i in seq_along(contents$active_names)) {
        makeActiveBinding(contents$active_names[[i]], contents$active[[i]], env)
    }
    if (!is.null(contents$enclos)) {
        parent.env(env) <- contents$enclos
    }
    attributes(env) <- contents$attributes
    for (name in contents$locked_bindings) {
        lockBinding(name, env)
    }
    if (contents$locked) {
        lockEnvironment(env)
    }
}

# Drops the pending bindings of `key`. Environments that refer to the
# object still need it, so it is then loaded into the memo instead.
suspend_discard <- function(key) {
    st <- suspend_env$restore
    for (name in st$names[[key]]) {
        if (
            identical(
                .ps.Call("ps_suspend_pending_key", globalenv(), name),
                key
            )
        ) {
            rm(list = name, envir = globalenv())
        }
    }
    if (exists(key, envir = st$failed, inherits = FALSE)) {
        return(FALSE)
    }
    suspend_load_for_envs(key)
}

# Loads an object referred to only from environments. Returns `FALSE` if
# nothing refers to it.
suspend_load_for_envs <- function(key) {
    st <- suspend_env$restore
    if (
        st$counts[[key]] <= 0L || exists(key, envir = st$memo, inherits = FALSE)
    ) {
        return(FALSE)
    }
    .ps.suspend_fetch(key)
    TRUE
}

# Binds fetch promises again for a failed object, to retry it
suspend_retry <- function(key) {
    suspend_rebind(key)
    rm(list = key, envir = suspend_env$restore$failed)
}

# Binds fresh fetch promises to the global names still bound to `key`. A
# promise whose evaluation was interrupted would warn when forced again.
suspend_rebind <- function(key) {
    st <- suspend_env$restore
    for (name in st$names[[key]]) {
        if (
            identical(
                .ps.Call("ps_suspend_pending_key", globalenv(), name),
                key
            )
        ) {
            suspend_bind_fetch(name, key, globalenv())
        }
    }
}
