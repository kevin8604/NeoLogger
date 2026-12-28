#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod annotations;
mod app;
mod chart;
mod columns;
mod config;
mod demo;
mod details;
mod export;
mod jobs;
mod loader;
mod log_fields;
mod log_view;
mod mcap_analysis;
mod mcap_snapshot;
mod mcap_tree;
mod navigation;
mod ordinary;
mod payload;
mod query_bar;
mod related;
mod stats;
mod text_workbench;
mod theme;
mod timeline;

fn main() -> eframe::Result<()> {
    leave_parent_console();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1320.0, 820.0])
            .with_min_inner_size([940.0, 560.0])
            .with_title("NeoLogger — 日志分析工作台"),
        ..Default::default()
    };
    eframe::run_native(
        "NeoLogger",
        options,
        Box::new(|cc| Ok(Box::new(app::NeoLogApp::new(cc)))),
    )
}

/// A console-subsystem exe opens its own terminal, and closing that terminal
/// ends the process. The window subsystem avoids the extra terminal. When the
/// app is started from an existing terminal, relaunch it outside that console
/// and job so the terminal can close on its own.
fn leave_parent_console() {
    #[cfg(all(not(test), target_os = "windows"))]
    win_console::leave();
}

#[cfg(all(not(test), target_os = "windows"))]
mod win_console {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GetConsoleWindow() -> *mut std::ffi::c_void;
        fn FreeConsole() -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }

    pub fn leave() {
        if std::env::var_os("NEOLOGGER_DETACHED").is_some() {
            return;
        }
        // A window-subsystem process does not inherit a console. Attaching to
        // the parent tells us this launch came from a terminal.
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        let from_terminal = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0
            || !unsafe { GetConsoleWindow() }.is_null();
        if !from_terminal {
            return;
        }
        unsafe { FreeConsole() };
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
        let mut child = std::process::Command::new(&exe);
        child
            .env("NEOLOGGER_DETACHED", "1")
            .args(std::env::args().skip(1))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        if child.spawn().is_ok() {
            std::process::exit(0);
        }
        // The terminal job may refuse breakaway. Ask the shell to open the
        // exe so the new process is not tied to this console.
        let file: Vec<u16> = exe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let operation = wide("open");
        let launched = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if launched > 32 {
            std::process::exit(0);
        }
        unsafe { FreeConsole() };
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
mod test_bag;
