//
// types.rs
//
// Copyright (C) 2024 Posit Software, PBC. All rights reserved.
//
//

#![allow(non_snake_case)]
#![allow(non_camel_case_types)]
#![allow(non_upper_case_globals)]

// Reexport all system specific R types
#[cfg_attr(target_family = "unix", allow(unused_imports))]
pub use crate::sys::types::*;

#[doc = "R_xlen_t is defined as int on 32-bit platforms, and that confuses Rust. Keeping it always as ptrdiff_t works fine even on 32-bit."]
pub type R_xlen_t = isize;

pub type SEXPTYPE = std::ffi::c_uint;
pub const NILSXP: u32 = 0;
pub const SYMSXP: u32 = 1;
pub const LISTSXP: u32 = 2;
pub const CLOSXP: u32 = 3;
pub const ENVSXP: u32 = 4;
pub const PROMSXP: u32 = 5;
pub const LANGSXP: u32 = 6;
pub const SPECIALSXP: u32 = 7;
pub const BUILTINSXP: u32 = 8;
pub const CHARSXP: u32 = 9;
pub const LGLSXP: u32 = 10;
pub const INTSXP: u32 = 13;
pub const REALSXP: u32 = 14;
pub const CPLXSXP: u32 = 15;
pub const STRSXP: u32 = 16;
pub const DOTSXP: u32 = 17;
pub const ANYSXP: u32 = 18;
pub const VECSXP: u32 = 19;
pub const EXPRSXP: u32 = 20;
pub const BCODESXP: u32 = 21;
pub const EXTPTRSXP: u32 = 22;
pub const WEAKREFSXP: u32 = 23;
pub const RAWSXP: u32 = 24;
pub const S4SXP: u32 = 25;
pub const NEWSXP: u32 = 30;
pub const FREESXP: u32 = 31;
pub const FUNSXP: u32 = 99;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SEXPREC {
    _unused: [u8; 0],
}

/// SEXP as a newtype rather than a type alias for `*mut SEXPREC`. This way
/// clippy doesn't see it as a raw pointer, avoiding
/// `clippy::not_unsafe_ptr_arg_deref` on every public function that takes a
/// SEXP. `#[repr(transparent)]` guarantees the same ABI as `*mut SEXPREC`
/// across FFI boundaries.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct SEXP(*mut SEXPREC);

impl SEXP {
    pub const fn null() -> Self {
        Self(std::ptr::null_mut())
    }

    pub fn is_null(self) -> bool {
        self.0.is_null()
    }
}

impl std::fmt::Debug for SEXP {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SEXP({:?})", self.0)
    }
}

impl std::fmt::Pointer for SEXP {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Pointer::fmt(&self.0, f)
    }
}

#[doc = "R 4.3 redefined `Rcomplex` to a union for compatibility with Fortran.\n But the old definition is compatible both the union version\n and the struct version.\n See: https://github.com/extendr/extendr/issues/524"]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct Rcomplex {
    pub r: f64,
    pub i: f64,
}

pub type Rboolean = u32;
pub const Rboolean_FALSE: Rboolean = 0;
pub const Rboolean_TRUE: Rboolean = 1;

pub type Rbyte = std::ffi::c_uchar;

pub type cetype_t = u32;
pub const cetype_t_CE_NATIVE: cetype_t = 0;
pub const cetype_t_CE_UTF8: cetype_t = 1;
pub const cetype_t_CE_LATIN1: cetype_t = 2;
pub const cetype_t_CE_BYTES: cetype_t = 3;
pub const cetype_t_CE_SYMBOL: cetype_t = 5;
pub const cetype_t_CE_ANY: cetype_t = 99;

pub type ParseStatus = u32;
pub const ParseStatus_PARSE_NULL: ParseStatus = 0;
pub const ParseStatus_PARSE_OK: ParseStatus = 1;
pub const ParseStatus_PARSE_INCOMPLETE: ParseStatus = 2;
pub const ParseStatus_PARSE_ERROR: ParseStatus = 3;
pub const ParseStatus_PARSE_EOF: ParseStatus = 4;

pub type DL_FUNC = Option<unsafe extern "C-unwind" fn() -> *mut std::ffi::c_void>;
pub type R_NativePrimitiveArgType = std::ffi::c_uint;
pub type R_CFinalizer_t = Option<unsafe extern "C-unwind" fn(SEXP)>;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct _DllInfo {
    _unused: [u8; 0],
}
pub type DllInfo = _DllInfo;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct R_CMethodDef {
    pub name: *const std::ffi::c_char,
    pub fun: DL_FUNC,
    pub numArgs: std::ffi::c_int,
    pub types: *mut R_NativePrimitiveArgType,
}

pub type R_FortranMethodDef = R_CMethodDef;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct R_CallMethodDef {
    pub name: *const std::ffi::c_char,
    pub fun: DL_FUNC,
    pub numArgs: std::ffi::c_int,
}

pub type R_ExternalMethodDef = R_CallMethodDef;

pub type R_pstream_format_t = std::ffi::c_uint;
pub const R_pstream_binary_format: R_pstream_format_t = 2;

pub type R_outpstream_t = *mut R_outpstream_st;
pub type R_inpstream_t = *mut R_inpstream_st;

pub type R_PersistHook = Option<unsafe extern "C-unwind" fn(SEXP, SEXP) -> SEXP>;

#[repr(C)]
pub struct R_outpstream_st {
    pub data: *mut std::ffi::c_void,
    pub type_: R_pstream_format_t,
    pub version: std::ffi::c_int,
    pub OutChar: Option<unsafe extern "C-unwind" fn(R_outpstream_t, std::ffi::c_int)>,
    pub OutBytes:
        Option<unsafe extern "C-unwind" fn(R_outpstream_t, *mut std::ffi::c_void, std::ffi::c_int)>,
    pub OutPersistHookFunc: R_PersistHook,
    pub OutPersistHookData: SEXP,
}

#[repr(C)]
pub struct R_inpstream_st {
    pub data: *mut std::ffi::c_void,
    pub type_: R_pstream_format_t,
    pub InChar: Option<unsafe extern "C-unwind" fn(R_inpstream_t) -> std::ffi::c_int>,
    pub InBytes:
        Option<unsafe extern "C-unwind" fn(R_inpstream_t, *mut std::ffi::c_void, std::ffi::c_int)>,
    pub InPersistHookFunc: R_PersistHook,
    pub InPersistHookData: SEXP,
    pub native_encoding: [std::ffi::c_char; 64],
    pub nat2nat_obj: *mut std::ffi::c_void,
    pub nat2utf8_obj: *mut std::ffi::c_void,
}
