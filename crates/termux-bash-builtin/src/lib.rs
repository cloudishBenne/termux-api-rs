//! Zero-fork pure-Rust Bash 5 loadable builtins (`enable -f`) backed by direct `/dev/binder` IPC.
//!
//! Load directly inside Termux Bash:
//! `enable -f ~/.local/lib/libtermux_api_bash.so termux-clipboard-get termux-clipboard-set termux-wake-lock termux-wake-unlock`

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_int};
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::ptr;

const BUILTIN_ENABLED: c_int = 0x01;
const EXECUTION_SUCCESS: c_int = 0;
const EXECUTION_FAILURE: c_int = 1;
const EX_USAGE: c_int = 2;

const TERMUX_PACKAGE: &str = "com.termux";
const TERMUX_USR_BIN: &str = "/data/data/com.termux/files/usr/bin";
const BASH_WAKE_LOCK_TAG: &str = "termux-api-rs:bash";

/// Bash `WORD_DESC` (`include/bash/command.h`).
#[repr(C)]
pub struct WordDesc {
    word: *const c_char,
    flags: c_int,
}

/// Bash `WORD_LIST` (`include/bash/command.h`).
#[repr(C)]
pub struct WordList {
    next: *const WordList,
    word: *const WordDesc,
}

/// Bash `struct builtin` (`include/bash/builtins.h`).
#[repr(C)]
pub struct BashBuiltin {
    name: *const c_char,
    function: extern "C" fn(*const WordList) -> c_int,
    flags: c_int,
    long_doc: *const *const c_char,
    short_doc: *const c_char,
    handle: *mut c_char,
}

#[repr(transparent)]
struct SyncDoc([*const c_char; 2]);

// SAFETY: `SyncDoc` stores only `'static` NUL-terminated byte-literal pointers and NULL.
#[allow(unsafe_code)]
unsafe impl Sync for SyncDoc {}

/// Writable `.data` wrapper for Bash `struct builtin` (`dlopen` mutates `flags` and `handle`).
#[repr(transparent)]
pub struct ExportedBuiltin(UnsafeCell<BashBuiltin>);

// SAFETY: Bash loads and executes builtins on its main shell thread and owns `handle`/`flags`.
#[allow(unsafe_code)]
unsafe impl Sync for ExportedBuiltin {}

impl ExportedBuiltin {
    const fn new(
        name: &'static [u8],
        function: extern "C" fn(*const WordList) -> c_int,
        doc: &'static SyncDoc,
        short_doc: &'static [u8],
    ) -> Self {
        Self(UnsafeCell::new(BashBuiltin {
            name: name.as_ptr().cast(),
            function,
            flags: BUILTIN_ENABLED,
            long_doc: doc.0.as_ptr(),
            short_doc: short_doc.as_ptr().cast(),
            handle: ptr::null_mut(),
        }))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ArgAction {
    ShowHelp,
    InvalidOption(String),
    Positional(Vec<String>),
}

/// Parses `-h` and `--` identically to upstream Termux `getopts :h` wrappers.
fn parse_args_h(args: &[String]) -> ArgAction {
    let mut positional = Vec::new();
    let mut after_double_dash = false;
    for arg in args {
        if after_double_dash {
            positional.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if arg == "-" || !arg.starts_with('-') {
            positional.push(arg.clone());
            continue;
        }
        if let Some(ch) = arg[1..].chars().next() {
            if ch == 'h' {
                return ArgAction::ShowHelp;
            }
            return ArgAction::InvalidOption(format!("-{ch}"));
        }
    }
    ArgAction::Positional(positional)
}

#[allow(unsafe_code)]
fn collect_word_list(mut list: *const WordList) -> Vec<String> {
    let mut out = Vec::new();
    while !list.is_null() {
        // SAFETY: Bash passes a valid NULL-terminated singly linked `WORD_LIST` for the call.
        let node = unsafe { &*list };
        if !node.word.is_null() {
            // SAFETY: Each non-null `WORD_DESC` has a valid NUL-terminated `word` pointer.
            let desc = unsafe { &*node.word };
            if !desc.word.is_null() {
                // SAFETY: `desc.word` is a NUL-terminated C string owned by Bash for this invocation.
                let text = unsafe { CStr::from_ptr(desc.word) }
                    .to_string_lossy()
                    .into_owned();
                out.push(text);
            }
        }
        list = node.next;
    }
    out
}

fn write_stdout_all(bytes: &[u8]) -> Result<(), String> {
    let mut out = io::stdout().lock();
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|err| format!("stdout write failed: {err}"))
}

fn fallback_stock(applet: &str, args: &[String], stdin_bytes: Option<&[u8]>) -> c_int {
    let stock = format!("{TERMUX_USR_BIN}/{applet}");
    if let Some(bytes) = stdin_bytes {
        let mut child = match Command::new(&stock)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                eprintln!("{applet}: fallback {stock} failed: {err}");
                return EXECUTION_FAILURE;
            }
        };
        if let Some(mut child_stdin) = child.stdin.take()
            && let Err(err) = child_stdin.write_all(bytes)
        {
            eprintln!("{applet}: fallback {stock} stdin failed: {err}");
            return EXECUTION_FAILURE;
        }
        match child.wait() {
            Ok(status) if status.success() => EXECUTION_SUCCESS,
            _ => EXECUTION_FAILURE,
        }
    } else {
        match Command::new(&stock).args(args).status() {
            Ok(status) if status.success() => EXECUTION_SUCCESS,
            Ok(_) => EXECUTION_FAILURE,
            Err(err) => {
                eprintln!("{applet}: fallback {stock} failed: {err}");
                EXECUTION_FAILURE
            }
        }
    }
}

fn run_clipboard_get(args: &[String]) -> c_int {
    match parse_args_h(args) {
        ArgAction::ShowHelp => {
            let _ = write_stdout_all(
                b"Usage: termux-clipboard-get\nGet the system clipboard text (0-fork /dev/binder).\n",
            );
            return EXECUTION_SUCCESS;
        }
        ArgAction::InvalidOption(opt) => {
            eprintln!("termux-clipboard-get: invalid option: {opt}");
            return EX_USAGE;
        }
        ArgAction::Positional(pos) if !pos.is_empty() => {
            eprintln!("termux-clipboard-get: unexpected argument(s)");
            return EX_USAGE;
        }
        ArgAction::Positional(_) => {}
    }

    match termux_ipc::clipboard_get() {
        Ok(bytes) => match write_stdout_all(&bytes) {
            Ok(()) => EXECUTION_SUCCESS,
            Err(err) => {
                eprintln!("termux-clipboard-get: {err}");
                EXECUTION_FAILURE
            }
        },
        Err(_) => fallback_stock("termux-clipboard-get", args, None),
    }
}

fn run_clipboard_set(args: &[String]) -> c_int {
    let positional = match parse_args_h(args) {
        ArgAction::ShowHelp => {
            let _ = write_stdout_all(
                b"Usage: termux-clipboard-set [text]\nSet the system clipboard text from args or stdin (0-fork /dev/binder).\n",
            );
            return EXECUTION_SUCCESS;
        }
        ArgAction::InvalidOption(opt) => {
            eprintln!("termux-clipboard-set: invalid option: {opt}");
            return EX_USAGE;
        }
        ArgAction::Positional(pos) => pos,
    };

    let (payload, from_stdin) = if positional.is_empty() {
        let mut buf = Vec::new();
        if let Err(err) = io::stdin().lock().read_to_end(&mut buf) {
            eprintln!("termux-clipboard-set: stdin read failed: {err}");
            return EXECUTION_FAILURE;
        }
        (buf, true)
    } else {
        (positional.join(" ").into_bytes(), false)
    };

    match termux_ipc::clipboard_set(&payload) {
        Ok(()) => EXECUTION_SUCCESS,
        Err(_) => fallback_stock(
            "termux-clipboard-set",
            args,
            from_stdin.then_some(payload.as_slice()),
        ),
    }
}

fn run_wake_lock(args: &[String]) -> c_int {
    match parse_args_h(args) {
        ArgAction::ShowHelp => {
            let _ = write_stdout_all(
                b"Usage: termux-wake-lock\nAcquire a process-bound PARTIAL_WAKE_LOCK directly via IPowerManager.\n",
            );
            return EXECUTION_SUCCESS;
        }
        ArgAction::InvalidOption(opt) => {
            eprintln!("termux-wake-lock: invalid option: {opt}");
            return EX_USAGE;
        }
        ArgAction::Positional(pos) if !pos.is_empty() => {
            eprintln!("termux-wake-lock: unexpected argument(s)");
            return EX_USAGE;
        }
        ArgAction::Positional(_) => {}
    }

    if termux_binder::wake_lock_acquire(BASH_WAKE_LOCK_TAG, TERMUX_PACKAGE).is_ok() {
        return EXECUTION_SUCCESS;
    }
    if termux_ipc::start_service("com.termux.service_wake_lock", termux_ipc::DEFAULT_TIMEOUT)
        .is_ok()
    {
        return EXECUTION_SUCCESS;
    }
    fallback_stock("termux-wake-lock", args, None)
}

fn run_wake_unlock(args: &[String]) -> c_int {
    match parse_args_h(args) {
        ArgAction::ShowHelp => {
            let _ = write_stdout_all(
                b"Usage: termux-wake-unlock\nRelease the shell-bound PARTIAL_WAKE_LOCK directly via IPowerManager.\n",
            );
            return EXECUTION_SUCCESS;
        }
        ArgAction::InvalidOption(opt) => {
            eprintln!("termux-wake-unlock: invalid option: {opt}");
            return EX_USAGE;
        }
        ArgAction::Positional(pos) if !pos.is_empty() => {
            eprintln!("termux-wake-unlock: unexpected argument(s)");
            return EX_USAGE;
        }
        ArgAction::Positional(_) => {}
    }

    if termux_binder::wake_lock_release().is_ok() {
        return EXECUTION_SUCCESS;
    }
    if termux_ipc::start_service(
        "com.termux.service_wake_unlock",
        termux_ipc::DEFAULT_TIMEOUT,
    )
    .is_ok()
    {
        return EXECUTION_SUCCESS;
    }
    fallback_stock("termux-wake-unlock", args, None)
}

extern "C" fn builtin_clipboard_get(list: *const WordList) -> c_int {
    let args = collect_word_list(list);
    run_clipboard_get(&args)
}

extern "C" fn builtin_clipboard_set(list: *const WordList) -> c_int {
    let args = collect_word_list(list);
    run_clipboard_set(&args)
}

extern "C" fn builtin_wake_lock(list: *const WordList) -> c_int {
    let args = collect_word_list(list);
    run_wake_lock(&args)
}

extern "C" fn builtin_wake_unlock(list: *const WordList) -> c_int {
    let args = collect_word_list(list);
    run_wake_unlock(&args)
}

static NAME_CLIP_GET: &[u8] = b"termux-clipboard-get\0";
static DOC_CLIP_GET_STR: &[u8] = b"Zero-fork direct /dev/binder clipboard-get\0";
static DOC_CLIP_GET: SyncDoc = SyncDoc([DOC_CLIP_GET_STR.as_ptr().cast(), ptr::null()]);

static NAME_CLIP_SET: &[u8] = b"termux-clipboard-set\0";
static DOC_CLIP_SET_STR: &[u8] = b"Zero-fork direct /dev/binder clipboard-set\0";
static DOC_CLIP_SET: SyncDoc = SyncDoc([DOC_CLIP_SET_STR.as_ptr().cast(), ptr::null()]);

static NAME_WAKE_LOCK: &[u8] = b"termux-wake-lock\0";
static DOC_WAKE_LOCK_STR: &[u8] = b"Zero-fork direct IPowerManager PARTIAL_WAKE_LOCK acquire\0";
static DOC_WAKE_LOCK: SyncDoc = SyncDoc([DOC_WAKE_LOCK_STR.as_ptr().cast(), ptr::null()]);

static NAME_WAKE_UNLOCK: &[u8] = b"termux-wake-unlock\0";
static DOC_WAKE_UNLOCK_STR: &[u8] = b"Zero-fork direct IPowerManager PARTIAL_WAKE_LOCK release\0";
static DOC_WAKE_UNLOCK: SyncDoc = SyncDoc([DOC_WAKE_UNLOCK_STR.as_ptr().cast(), ptr::null()]);

#[allow(unsafe_code)]
#[unsafe(export_name = "termux-clipboard-get_struct")]
pub static TERMUX_CLIPBOARD_GET_STRUCT: ExportedBuiltin = ExportedBuiltin::new(
    NAME_CLIP_GET,
    builtin_clipboard_get,
    &DOC_CLIP_GET,
    DOC_CLIP_GET_STR,
);

#[allow(unsafe_code)]
#[unsafe(export_name = "termux-clipboard-set_struct")]
pub static TERMUX_CLIPBOARD_SET_STRUCT: ExportedBuiltin = ExportedBuiltin::new(
    NAME_CLIP_SET,
    builtin_clipboard_set,
    &DOC_CLIP_SET,
    DOC_CLIP_SET_STR,
);

#[allow(unsafe_code)]
#[unsafe(export_name = "termux-wake-lock_struct")]
pub static TERMUX_WAKE_LOCK_STRUCT: ExportedBuiltin = ExportedBuiltin::new(
    NAME_WAKE_LOCK,
    builtin_wake_lock,
    &DOC_WAKE_LOCK,
    DOC_WAKE_LOCK_STR,
);

#[allow(unsafe_code)]
#[unsafe(export_name = "termux-wake-unlock_struct")]
pub static TERMUX_WAKE_UNLOCK_STRUCT: ExportedBuiltin = ExportedBuiltin::new(
    NAME_WAKE_UNLOCK,
    builtin_wake_unlock,
    &DOC_WAKE_UNLOCK,
    DOC_WAKE_UNLOCK_STR,
);

#[cfg(test)]
mod tests {
    use super::{
        ArgAction, EX_USAGE, EXECUTION_SUCCESS, parse_args_h, run_clipboard_get, run_wake_lock,
    };

    #[test]
    fn parse_args_h_handles_help_double_dash_and_invalid_flags() {
        assert_eq!(parse_args_h(&["-h".to_owned()]), ArgAction::ShowHelp);
        assert_eq!(
            parse_args_h(&["--".to_owned(), "-h".to_owned(), "text".to_owned()]),
            ArgAction::Positional(vec!["-h".to_owned(), "text".to_owned()])
        );
        assert_eq!(
            parse_args_h(&["-x".to_owned()]),
            ArgAction::InvalidOption("-x".to_owned())
        );
        assert_eq!(
            parse_args_h(&["hello".to_owned(), "world".to_owned()]),
            ArgAction::Positional(vec!["hello".to_owned(), "world".to_owned()])
        );
    }

    #[test]
    fn help_and_usage_exit_codes_match_bash_conventions() {
        assert_eq!(run_clipboard_get(&["-h".to_owned()]), EXECUTION_SUCCESS);
        assert_eq!(run_clipboard_get(&["extra".to_owned()]), EX_USAGE);
        assert_eq!(run_wake_lock(&["-h".to_owned()]), EXECUTION_SUCCESS);
        assert_eq!(run_wake_lock(&["-z".to_owned()]), EX_USAGE);
    }
}
