/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Diagnostics: a log file, a panic hook and (on Windows) a crash handler,
//! so failures are never silent in the GUI build.

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
static START: OnceLock<Instant> = OnceLock::new();

/// `facet-client.log` in the per-user data directory (next to the executable
/// when there is none).
pub fn log_path() -> Option<std::path::PathBuf> {
    let dir = crate::config::data_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("facet-client.log"))
}

pub fn init() {
    START.get_or_init(Instant::now);
    if let Some(f) = log_path().and_then(|p| std::fs::File::create(p).ok()) {
        *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
    std::panic::set_hook(Box::new(|info| {
        let name = std::thread::current().name().unwrap_or("unnamed").to_owned();
        let msg = format!("crash: panic in thread '{name}': {info}");
        log(&msg);
        log(&std::backtrace::Backtrace::force_capture().to_string());
        message_box(&msg);
        std::process::exit(101);
    }));
    #[cfg(windows)]
    win::install_crash_handler();
    log(&format!(
        "facet-client {} ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
}

pub fn log(s: &str) {
    let t = START.get().map_or(0.0, |s| s.elapsed().as_secs_f64());
    eprintln!("facet-client: {s}");
    let mut g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = g.as_mut() {
        let _ = writeln!(f, "[{t:8.2}] {s}");
        let _ = f.flush();
    }
}

pub fn message_box(msg: &str) {
    #[cfg(windows)]
    win::message_box(msg);
    #[cfg(target_os = "macos")]
    {
        // Works from any thread and before the event loop exists.
        let mut text = msg.to_owned();
        if let Some(p) = log_path() {
            text += &format!("\n\nLog: {}", p.display());
        }
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(format!("display alert \"Facet\" message {} as critical", quote(&text)))
            .status();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut text = msg.to_owned();
        if let Some(p) = log_path() {
            text += &format!("\n\nLog: {}", p.display());
        }
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Facet")
            .set_description(&text)
            .show();
    }
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::System::Diagnostics::Debug::{SetUnhandledExceptionFilter, EXCEPTION_POINTERS};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    pub fn message_box(msg: &str) {
        let mut text = msg.to_owned();
        if let Some(p) = super::log_path() {
            text += &format!("\n\nLog: {}", p.display());
        }
        let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (text, title) = (w(&text), w("Facet"));
        unsafe {
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }

    unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
        let rec = unsafe { &*(*info).ExceptionRecord };
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        let addr = rec.ExceptionAddress as usize;
        let what = match rec.ExceptionCode as u32 {
            0xC0000005 => "access violation",
            0xC00000FD => "stack overflow",
            0xC000001D => "illegal instruction (CPU lacks a required instruction set?)",
            0xC0000409 => "stack buffer overrun / fail-fast",
            _ => "unhandled exception",
        };
        let msg = format!(
            "crash: {what} (code 0x{:08X}) at 0x{addr:X} (exe+0x{:X})",
            rec.ExceptionCode as u32,
            addr.wrapping_sub(base)
        );
        super::log(&msg);
        message_box(&msg);
        0 // EXCEPTION_CONTINUE_SEARCH
    }

    pub fn install_crash_handler() {
        unsafe {
            SetUnhandledExceptionFilter(Some(on_crash));
        }
    }
}
