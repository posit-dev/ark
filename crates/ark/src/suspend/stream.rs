//
// stream.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! Serialization of R objects to and from files through `R_Serialize()`.
//!
//! Writing goes through a buffered Rust writer, optionally compressed with
//! zstd level 1, and counts bytes so the save can report progress while R is
//! inside one long `R_Serialize()` call. Each object is written as its own
//! zstd frame, so one record of a bundle file can be read on its own.

use std::collections::HashMap;
use std::ffi::c_int;
use std::ffi::c_void;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use anyhow::anyhow;
use harp::r_symbol;
use harp::utils::r_inherits;
use harp::utils::r_is_unbound;
use harp::utils::r_typeof;
use harp::RObject;
use libr::*;

/// Bytes written since the current save started, for progress reports.
pub(crate) static BYTES_WRITTEN: AtomicU64 = AtomicU64::new(0);

/// The bundle file of environment records, open while a save writes it.
static BUNDLE: Mutex<Option<Bundle>> = Mutex::new(None);

struct Bundle {
    out: CountingWriter,
    compress: bool,
}

/// Counts bytes on their way into the file, so the count is the file
/// position once flushed.
struct CountingWriter {
    inner: BufWriter<File>,
    position: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.position += n as u64;
        BYTES_WRITTEN.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl CountingWriter {
    fn create(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        set_private(&file)?;
        Ok(Self {
            inner: BufWriter::with_capacity(1 << 20, file),
            position: 0,
        })
    }

    /// Flushes and syncs to disk.
    fn finish(mut self) -> std::io::Result<u64> {
        self.inner.flush()?;
        self.inner.get_ref().sync_all()?;
        Ok(self.position)
    }
}

#[cfg(unix)]
fn set_private(file: &File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private(_file: &File) -> std::io::Result<()> {
    Ok(())
}

/// Writes `value` to `out`, as a zstd frame if `compress`. Returns the
/// number of bytes written.
fn write_value(
    out: &mut CountingWriter,
    value: SEXP,
    hook: SEXP,
    compress: bool,
) -> anyhow::Result<u64> {
    let start = out.position;

    if compress {
        let mut encoder = zstd::Encoder::new(&mut *out, 1)?;
        serialize(&mut encoder, value, hook)?;
        encoder.finish()?;
    } else {
        serialize(out, value, hook)?;
    }

    Ok(out.position - start)
}

struct OutState<'a> {
    out: &'a mut dyn Write,
    error: Option<std::io::Error>,
}

fn serialize(out: &mut dyn Write, value: SEXP, hook: SEXP) -> anyhow::Result<()> {
    let mut state = OutState { out, error: None };
    let mut stream = std::mem::MaybeUninit::<R_outpstream_st>::zeroed();

    let result = harp::try_catch(|| unsafe {
        R_InitOutPStream(
            stream.as_mut_ptr(),
            &mut state as *mut OutState as *mut c_void,
            R_pstream_binary_format,
            3,
            Some(out_char),
            Some(out_bytes),
            persist_hook(hook),
            hook,
        );
        R_Serialize(value, stream.as_mut_ptr());
    });

    if let Some(err) = state.error {
        return Err(err.into());
    }
    result.map_err(error_message)?;
    Ok(())
}

unsafe extern "C-unwind" fn out_char(stream: R_outpstream_t, c: c_int) {
    let byte = c as u8;
    out_bytes(stream, &byte as *const u8 as *mut c_void, 1);
}

unsafe extern "C-unwind" fn out_bytes(stream: R_outpstream_t, buf: *mut c_void, n: c_int) {
    let state = &mut *((*stream).data as *mut OutState);
    let buf = std::slice::from_raw_parts(buf as *const u8, n as usize);

    let Err(err) = state.out.write_all(buf) else {
        return;
    };

    // Stop serializing. No destructors are pending in this frame.
    state.error = Some(err);
    Rf_error(c"Can't write suspend file.".as_ptr());
}

fn persist_hook(hook: SEXP) -> R_PersistHook {
    if hook == unsafe { R_NilValue } {
        None
    } else {
        Some(call_hook)
    }
}

/// Calls the R function `fun` on `x`, like R's own `serialize(refhook = )`.
unsafe extern "C-unwind" fn call_hook(x: SEXP, fun: SEXP) -> SEXP {
    let call = Rf_protect(Rf_lang2(fun, x));
    let out = Rf_eval(call, R_BaseEnv);
    Rf_unprotect(1);
    out
}

/// Reads one value from `path`. With `length`, reads the record of that many
/// bytes at `offset`; otherwise the whole file.
fn read_value(
    path: &Path,
    offset: u64,
    length: Option<u64>,
    hook: SEXP,
    compress: bool,
) -> anyhow::Result<RObject> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let file = BufReader::with_capacity(1 << 20, file);

    let mut input: Box<dyn Read> = match length {
        Some(length) => Box::new(file.take(length)),
        None => Box::new(file),
    };
    if compress {
        input = Box::new(zstd::Decoder::new(input)?);
    }

    unserialize(&mut input, hook)
}

struct InState<'a> {
    input: &'a mut dyn Read,
    error: Option<std::io::Error>,
}

fn unserialize(input: &mut dyn Read, hook: SEXP) -> anyhow::Result<RObject> {
    let mut state = InState { input, error: None };
    let mut stream = std::mem::MaybeUninit::<R_inpstream_st>::zeroed();

    let result = harp::try_catch(|| unsafe {
        R_InitInPStream(
            stream.as_mut_ptr(),
            &mut state as *mut InState as *mut c_void,
            R_pstream_binary_format,
            Some(in_char),
            Some(in_bytes),
            persist_hook(hook),
            hook,
        );
        RObject::from(R_Unserialize(stream.as_mut_ptr()))
    });

    if let Some(err) = state.error {
        return Err(anyhow!("Can't read suspend file: {err}"));
    }
    result.map_err(error_message)
}

/// The message of an R error, without the backtraces it carries
pub(crate) fn error_message(err: harp::Error) -> anyhow::Error {
    match err {
        harp::Error::TryCatchError(err) => anyhow!("{}", err.message),
        harp::Error::TopLevelExecError { message, .. } => anyhow!("{}", message.trim()),
        err => anyhow!("{err}"),
    }
}

unsafe extern "C-unwind" fn in_char(stream: R_inpstream_t) -> c_int {
    let mut byte = 0u8;
    in_bytes(stream, &mut byte as *mut u8 as *mut c_void, 1);
    byte as c_int
}

unsafe extern "C-unwind" fn in_bytes(stream: R_inpstream_t, buf: *mut c_void, n: c_int) {
    let state = &mut *((*stream).data as *mut InState);
    let buf = std::slice::from_raw_parts_mut(buf as *mut u8, n as usize);

    let Err(err) = state.input.read_exact(buf) else {
        return;
    };

    state.error = Some(err);
    Rf_error(c"Can't read suspend file.".as_ptr());
}

pub(crate) fn bundle_open(path: &Path, compress: bool) -> anyhow::Result<()> {
    let out = CountingWriter::create(path)?;
    *BUNDLE.lock().unwrap() = Some(Bundle { out, compress });
    Ok(())
}

/// Closes the bundle, flushed and synced. Returns its size.
pub(crate) fn bundle_close() -> anyhow::Result<u64> {
    let Some(bundle) = BUNDLE.lock().unwrap().take() else {
        return Ok(0);
    };
    Ok(bundle.out.finish()?)
}

/// Writes `value` to a new file at `path`, synced to disk. Returns its size.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_write_file(
    path: SEXP,
    value: SEXP,
    hook: SEXP,
    compress: SEXP,
) -> anyhow::Result<SEXP> {
    let path: String = RObject::view(path).try_into()?;
    let compress: bool = RObject::view(compress).try_into()?;

    let mut out = CountingWriter::create(Path::new(&path))?;
    write_value(&mut out, value, hook, compress)?;
    let bytes = out.finish()?;

    Ok(RObject::from(bytes as f64).sexp)
}

/// Appends `value` to the open bundle. Returns `c(offset, length)`.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_write_record(
    value: SEXP,
    hook: SEXP,
) -> anyhow::Result<SEXP> {
    let mut bundle = BUNDLE.lock().unwrap();
    let Some(bundle) = bundle.as_mut() else {
        return Err(anyhow!("No suspend bundle is open"));
    };

    let offset = bundle.out.position;
    let length = write_value(&mut bundle.out, value, hook, bundle.compress)?;

    Ok(RObject::from(&vec![offset as f64, length as f64]).sexp)
}

/// Reads a value written by `ps_suspend_write_file()` (`offset` is `NULL`)
/// or `ps_suspend_write_record()` (`offset` is `c(offset, length)`).
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_read(
    path: SEXP,
    offset: SEXP,
    hook: SEXP,
    compress: SEXP,
) -> anyhow::Result<SEXP> {
    let path: String = RObject::view(path).try_into()?;
    let compress: bool = RObject::view(compress).try_into()?;

    let (offset, length) = if offset == R_NilValue {
        (0, None)
    } else {
        let range = RObject::view(offset);
        let (Some(offset), Some(length)) = (range.get_f64(0)?, range.get_f64(1)?) else {
            return Err(anyhow!("Expected `c(offset, length)`"));
        };
        (offset as u64, Some(length as u64))
    };

    Ok(read_value(Path::new(&path), offset, length, hook, compress)?.sexp)
}

/// An identity for `x`, to find values bound in several places.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_address(x: SEXP) -> anyhow::Result<SEXP> {
    let address = format!("{:p}", x);
    Ok(RObject::from(address).sexp)
}

/// For an external pointer: whether its address is null or `R_NilValue`, the
/// external pointers in its tag and protected slots, and its tag if that is a
/// symbol. Pointers with such an address lose nothing when saved. data.table's
/// self-reference is one, and its protected slot holds a pointer back to the
/// table.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_extptr_info(x: SEXP) -> anyhow::Result<SEXP> {
    if r_typeof(x) != EXTPTRSXP {
        return Ok(harp::r_null());
    }

    let address = R_ExternalPtrAddr(x);
    let is_null =
        address.is_null() || address == std::mem::transmute::<SEXP, *mut c_void>(R_NilValue);
    let inner: Vec<SEXP> = [R_ExternalPtrTag(x), R_ExternalPtrProtected(x)]
        .into_iter()
        .filter(|slot| r_typeof(*slot) == EXTPTRSXP)
        .collect();

    let out = RObject::from(Rf_allocVector(VECSXP, 3));
    SET_VECTOR_ELT(out.sexp, 0, Rf_ScalarLogical(is_null as i32));
    let list = RObject::from(Rf_allocVector(VECSXP, inner.len() as R_xlen_t));
    for (i, ptr) in inner.into_iter().enumerate() {
        SET_VECTOR_ELT(list.sexp, i as R_xlen_t, ptr);
    }
    SET_VECTOR_ELT(out.sexp, 1, list.sexp);
    let tag = R_ExternalPtrTag(x);
    if r_typeof(tag) == SYMSXP {
        SET_VECTOR_ELT(out.sexp, 2, tag);
    }
    Ok(out.sexp)
}

/// `bindings` with each forced promise replaced by its value. Unforced
/// promises stay as they are.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_forced_values(bindings: SEXP) -> anyhow::Result<SEXP> {
    let out = RObject::from(Rf_shallow_duplicate(bindings));
    for i in 0..Rf_xlength(out.sexp) {
        let x = VECTOR_ELT(out.sexp, i);
        if r_typeof(x) == PROMSXP && !r_is_unbound(PRVALUE(x)) {
            SET_VECTOR_ELT(out.sexp, i, PRVALUE(x));
        }
    }
    Ok(out.sexp)
}

/// Replaces the large global objects found inside the lists and attributes
/// of `x` by their sentinel environments, so `x` is written with references
/// to them. `values` are the global objects and `sentinels` their sentinels,
/// `NULL` for those that can't be referred to. Also drops the pointers readr
/// attaches to its data frames, and httr to its responses. `x` itself is not
/// modified: lists on the way to a change are shallow copies.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_share(
    x: SEXP,
    values: SEXP,
    sentinels: SEXP,
    min_bytes: SEXP,
) -> anyhow::Result<SEXP> {
    let mut share = Share {
        index: (0..Rf_xlength(values))
            .map(|i| (VECTOR_ELT(values, i), i))
            .collect(),
        sentinels,
        min_bytes: RObject::view(min_bytes).try_into()?,
        large: HashMap::new(),
    };
    Ok(share.walk(x, 0).map_or(x, |copy| copy.sexp))
}

/// Lists nested deeper are written as they are
const MAX_SHARE_DEPTH: usize = 100;

struct Share {
    index: HashMap<SEXP, R_xlen_t>,
    sentinels: SEXP,
    min_bytes: i32,
    /// Sizes checked so far, by index
    large: HashMap<R_xlen_t, bool>,
}

impl Share {
    /// A copy of `x` with the changes, or `None` if nothing in it changed
    unsafe fn walk(&mut self, x: SEXP, depth: usize) -> Option<RObject> {
        let kind = r_typeof(x);
        if depth > MAX_SHARE_DEPTH || (kind != VECSXP && kind != S4SXP) {
            return None;
        }
        let mut copy: Option<RObject> = None;

        if kind == VECSXP {
            for i in 0..Rf_xlength(x) {
                let Some(new) = self.replace(VECTOR_ELT(x, i), depth) else {
                    continue;
                };
                let copy = copy.get_or_insert_with(|| RObject::from(Rf_shallow_duplicate(x)));
                SET_VECTOR_ELT(copy.sexp, i, new.sexp);
            }
        }

        let mut node = ATTRIB(x);
        let mut i = 0;
        while node != R_NilValue {
            if let Some(new) = self.replace(CAR(node), depth) {
                let copy = copy.get_or_insert_with(|| RObject::from(Rf_shallow_duplicate(x)));
                let mut cell = ATTRIB(copy.sexp);
                for _ in 0..i {
                    cell = CDR(cell);
                }
                SETCAR(cell, new.sexp);
            }
            node = CDR(node);
            i += 1;
        }

        // readr's parsing problems, which live in memory outside of R.
        // Without them, `readr::problems()` reports none.
        let problems = r_symbol!("problems");
        if r_inherits(x, "data.frame") && r_typeof(Rf_getAttrib(x, problems)) == EXTPTRSXP {
            let copy = copy.get_or_insert_with(|| RObject::from(Rf_shallow_duplicate(x)));
            Rf_setAttrib(copy.sexp, problems, R_NilValue);
        }

        // The curl handle that made the request. The response is complete
        // without it.
        if kind == VECSXP && r_inherits(x, "response") {
            for i in 0..Rf_xlength(x) {
                let elt = VECTOR_ELT(x, i);
                if r_typeof(elt) == EXTPTRSXP && r_inherits(elt, "curl_handle") {
                    let copy = copy.get_or_insert_with(|| RObject::from(Rf_shallow_duplicate(x)));
                    SET_VECTOR_ELT(copy.sexp, i, R_NilValue);
                }
            }
        }

        copy
    }

    /// The sentinel for `x`, or `x` with replacements inside it
    unsafe fn replace(&mut self, x: SEXP, depth: usize) -> Option<RObject> {
        if let Some(&i) = self.index.get(&x) {
            let sentinel = VECTOR_ELT(self.sentinels, i);
            if sentinel != R_NilValue && self.is_large(i, x) {
                return Some(RObject::view(sentinel));
            }
        }
        self.walk(x, depth + 1)
    }

    fn is_large(&mut self, i: R_xlen_t, x: SEXP) -> bool {
        let min_bytes = self.min_bytes as usize;
        *self
            .large
            .entry(i)
            .or_insert_with(|| harp::size::r_size(x).is_ok_and(|size| size >= min_bytes))
    }
}
