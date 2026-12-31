//! Small system calls the rest of the app needs, on macOS.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager};

use crate::i18n::Language;

/// No native handle is needed on macOS.
pub fn window_handle(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

pub fn set_taskbar_button(_window: isize, _visible: bool) {}

pub fn exclude_from_capture(_window: isize, _exclude: bool) {}

/// Whether a recording is in progress: quitting then asks first.
static RECORDING: AtomicBool = AtomicBool::new(false);
/// The window that asks.
static WINDOW: OnceLock<egui::Context> = OnceLock::new();

pub fn set_recording(recording: bool) {
    RECORDING.store(recording, Ordering::Relaxed);
}

/// While recording, makes Cmd+Q, Quit in the Dock and another program's request to quit do what
/// the window's close button does: macOS ends the program without closing the window, so nothing
/// was asked.
pub fn ask_before_quitting(ctx: &egui::Context) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() else { return };
    let _ = WINDOW.set(ctx.clone());
    let delegate: &AnyObject = (*delegate).as_ref();
    answer_quit(delegate.class());
}

type ShouldQuit = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> NSApplicationTerminateReply;

/// macOS asks the application's delegate whether to quit. It is winit's, which has to stay and
/// does not answer that: its class gets the method. If it answers, itself or through the class it
/// is made from, as in a later winit perhaps, it is left as it is.
fn answer_quit(class: &AnyClass) {
    let quits = sel!(applicationShouldTerminate:);
    if class.responds_to(quits) {
        return;
    }
    // It returns an NSUInteger ("Q"), and takes the object, the selector and the application.
    unsafe {
        let method = std::mem::transmute::<ShouldQuit, Imp>(should_quit);
        objc2::ffi::class_addMethod(std::ptr::from_ref(class).cast_mut(), quits, method, c"Q@:@".as_ptr());
    }
}

/// Calls quitting off rather than putting it off (NSTerminateLater), during which macOS runs the
/// program as under a dialog of its own: the question is in the window, and Exit there quits.
extern "C-unwind" fn should_quit(_delegate: &AnyObject, _: Sel, app: &AnyObject) -> NSApplicationTerminateReply {
    let request = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent();
    match WINDOW.get() {
        Some(ctx) if asks_before(RECORDING.load(Ordering::Relaxed), request.as_deref()) => {
            // Hidden (Cmd+H), the window would not show the question.
            let _: () = unsafe { msg_send![app, unhide: None::<&AnyObject>] };
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            NSApplicationTerminateReply::TerminateCancel
        }
        _ => NSApplicationTerminateReply::TerminateNow,
    }
}

/// Whether to ask before quitting. `request`: the Apple event that wants it, none for Cmd+Q and the
/// menu. Logging out, restarting and shutting down say so in theirs, and are not held up, as on
/// Windows: the user was asked by macOS already, and with nobody there to answer, a question would
/// call them off. macOS waits until the recording is saved.
fn asks_before(recording: bool, request: Option<&NSAppleEventDescriptor>) -> bool {
    // kAEReallyLogOut, kAERestart and kAEShutDown.
    let session_ends = |reason| [*b"rlgo", *b"rest", *b"shut"].map(u32::from_be_bytes).contains(&reason);
    recording && !request.and_then(quit_reason).is_some_and(session_ends)
}

/// The reason a request to quit gives, if any (kAEQuitReason).
fn quit_reason(request: &NSAppleEventDescriptor) -> Option<u32> {
    let reason: Option<Retained<NSAppleEventDescriptor>> = unsafe { msg_send![request, attributeDescriptorForKeyword: u32::from_be_bytes(*b"why?")] };
    reason.map(|reason| reason.typeCodeValue())
}

/// CPU time used by this process so far, in 100 ns units.
pub fn process_cpu_time() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Some((micros(usage.ru_utime) + micros(usage.ru_stime)) * 10)
}

/// The space free for Tinycorder on the disk of `dir`, a folder that exists, in bytes. None where
/// the system does not tell, as a portal's folder may not.
pub fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // Not statvfs, whose 32-bit count starts again from 0 at 16 TB.
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(c_path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    (info.f_blocks > 0).then(|| info.f_bavail * u64::from(info.f_bsize))
}

/// The local date and time: year, month, day, hour, minute, second.
pub fn local_time() -> [u32; 6] {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut t = std::mem::MaybeUninit::<libc::tm>::zeroed();
    if unsafe { libc::localtime_r(&now, t.as_mut_ptr()) }.is_null() {
        return [1970, 1, 1, 0, 0, 0];
    }
    let t = unsafe { t.assume_init() };
    [t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec].map(|v| v.max(0) as u32)
}

/// The first language in the user's list of preferred languages that Tinycorder has; English if
/// none.
pub fn system_language() -> Language {
    let preferred = objc2_foundation::NSLocale::preferredLanguages();
    first_supported(preferred.iter().map(|l| l.to_string()))
}

fn first_supported(preferred: impl IntoIterator<Item = String>) -> Language {
    preferred.into_iter().find_map(|l| Language::from_supported_locale(&l)).unwrap_or(Language::English)
}

/// The interface keeps its bundled font.
pub fn ui_fonts() -> Option<[(eframe::egui::epaint::text::Blob, u32); 2]> {
    None
}

/// A system font with the characters of Chinese or Japanese, as the file and the face in it.
pub fn cjk_font(language: Language) -> Option<(eframe::egui::epaint::text::Blob, u32)> {
    // Each language's own font first: the same characters are drawn differently in each.
    let files: &[(&str, u32)] = match language {
        Language::Japanese => &[("ヒラギノ角ゴシック W3.ttc", 0), ("Hiragino Sans GB.ttc", 0)],
        Language::ChineseSimplified => &[("Hiragino Sans GB.ttc", 0), ("STHeiti Light.ttc", 1)],
        Language::ChineseTraditional => &[("STHeiti Light.ttc", 0)],
        _ => return None,
    };
    let fonts = Path::new("/System/Library/Fonts");
    files.iter().find_map(|&(file, index)| std::fs::read(fonts.join(file)).ok().map(|bytes| (std::sync::Arc::new(bytes) as _, index)))
}

/// None yet: names in other scripts are still boxes on macOS.
pub fn name_fonts() -> Vec<crate::app::NameFont> {
    Vec::new()
}

/// Files are written where the user chose: nothing is lost when Tinycorder closes.
pub fn volatile(_path: &Path) -> bool {
    false
}

/// On Windows, a notice kept out of captures. Nothing here: a notification would end up in the
/// recording.
pub fn flash(_text: &str, _on: bool) {}

/// Shows `text` in a notification, on its own thread.
pub fn notify(text: &str) {
    if cfg!(test) {
        return;
    }
    let script = format!("display notification {} with title \"Tinycorder\"", applescript_text(text));
    std::thread::spawn(move || {
        let _ = Command::new("osascript").arg("-e").arg(script).output();
    });
}

/// `text` as an AppleScript string.
fn applescript_text(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Opens `dir` in the Finder.
pub fn open_folder(dir: &Path) {
    let _ = Command::new("open").arg(dir).spawn().map(reap);
}

/// Opens `file` with its default program.
pub fn open_file(file: &Path) {
    let _ = Command::new("open").arg(file).spawn().map(reap);
}

/// Opens the folder that holds `file` in the Finder, with the file selected.
pub fn show_in_folder(file: &Path) {
    let _ = Command::new("open").arg("-R").arg(file).spawn().map(reap);
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) {
    let _ = Command::new("open").arg(url).spawn().map(reap);
}

/// The macOS version, the Mac's model and its chip, for a bug report, such as
/// "macOS 26.1, Mac16,12, Apple M4".
pub fn system_name() -> String {
    let read = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output().ok()?;
        Some(String::from_utf8(out.stdout).ok()?.trim().to_owned()).filter(|text| !text.is_empty())
    };
    let mut parts = vec![read("/usr/bin/sw_vers", &["-productVersion"]).map_or_else(|| "macOS".to_owned(), |v| format!("macOS {v}"))];
    parts.extend(read("/usr/sbin/sysctl", &["-n", "hw.model"]));
    parts.extend(read("/usr/sbin/sysctl", &["-n", "machdep.cpu.brand_string"]));
    parts.join(", ")
}

/// Waits for a helper on a thread of its own, so it does not stay a zombie.
fn reap(mut child: std::process::Child) {
    std::thread::spawn(move || child.wait());
}

/// Paths are shown as they are.
pub fn display_path(path: &Path) -> PathBuf {
    path.to_owned()
}

/// macOS programs keep their terminal; nothing to do.
pub fn attach_console() {}

pub fn http_get(_url: &str) -> Result<String, String> {
    Err(super::not_yet())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_language_tinycorder_has_is_used() {
        let list = |l: &[&str]| first_supported(l.iter().map(|s| s.to_string()));
        assert_eq!(list(&["sv-SE", "de-DE", "en-US"]), Language::German);
        assert_eq!(list(&["zh-Hant-TW"]), Language::ChineseTraditional);
        assert_eq!(list(&["zh-Hans-CN"]), Language::ChineseSimplified);
        assert_eq!(list(&["pt-BR"]), Language::PortugueseBrazil);
        assert_eq!(list(&["ko-KR"]), Language::English);
        assert_eq!(list(&[]), Language::English);
    }

    #[test]
    fn quitting_asks_while_recording_unless_the_session_ends() {
        let code = |code: &[u8; 4]| u32::from_be_bytes(*code);
        let quit = |reason: Option<&[u8; 4]>| {
            let class = objc2::class!(NSAppleEventDescriptor);
            let nobody = None::<&NSAppleEventDescriptor>;
            let event: Retained<NSAppleEventDescriptor> =
                unsafe { msg_send![class, appleEventWithEventClass: code(b"aevt"), eventID: code(b"quit"), targetDescriptor: nobody, returnID: -1_i16, transactionID: 0_i32] };
            if let Some(reason) = reason {
                let reason = NSAppleEventDescriptor::descriptorWithTypeCode(code(reason));
                let _: () = unsafe { msg_send![&event, setAttributeDescriptor: &*reason, forKeyword: code(b"why?")] };
            }
            event
        };
        assert!(asks_before(true, None), "Cmd+Q");
        assert!(asks_before(true, Some(&quit(None))), "the Dock or another program");
        assert!(asks_before(true, Some(&quit(Some(b"quia")))), "a reason that is not the session's end");
        for reason in [b"rlgo", b"rest", b"shut"] {
            assert!(!asks_before(true, Some(&quit(Some(reason)))), "logging out, restarting or shutting down");
        }
        assert!(!asks_before(false, None) && !asks_before(false, Some(&quit(None))), "nothing is recorded");
    }

    #[test]
    fn only_a_delegate_that_does_not_answer_quitting_gets_an_answer() {
        extern "C-unwind" fn own(_: &AnyObject, _: Sel, _: &AnyObject) -> NSApplicationTerminateReply {
            NSApplicationTerminateReply::TerminateLater
        }
        let quits = sel!(applicationShouldTerminate:);
        let class = |name| objc2::runtime::ClassBuilder::new(name, objc2::class!(NSObject)).unwrap();
        let silent = class(c"TinycorderSilentDelegate").register();
        assert!(!silent.responds_to(quits));
        answer_quit(silent);
        assert!(silent.responds_to(quits));
        let mut answering = class(c"TinycorderAnsweringDelegate");
        unsafe { answering.add_method(quits, own as extern "C-unwind" fn(_, _, _) -> _) };
        let answering = answering.register();
        let heir = objc2::runtime::ClassBuilder::new(c"TinycorderHeirDelegate", answering).unwrap().register();
        let before = answering.instance_method(quits).unwrap().implementation();
        for class in [answering, heir] {
            answer_quit(class);
            assert!(std::ptr::fn_addr_eq(class.instance_method(quits).unwrap().implementation(), before), "{class}");
        }
    }

    #[test]
    fn notification_text_cannot_end_the_script_string() {
        assert_eq!(applescript_text(r#"say "hi" \ bye"#), r#""say \"hi\" \\ bye""#);
    }

    #[test]
    fn the_local_time_is_a_date() {
        let [year, month, day, hour, minute, second] = local_time();
        assert!(year >= 2024 && (1..=12).contains(&month) && (1..=31).contains(&day));
        assert!(hour < 24 && minute < 60 && second < 61);
    }

    #[test]
    fn each_cjk_language_has_a_system_font() {
        for language in [Language::Japanese, Language::ChineseSimplified, Language::ChineseTraditional] {
            assert!(cjk_font(language).is_some(), "{language:?}");
        }
        assert!(cjk_font(Language::German).is_none());
    }
}
