// the real meat and potatoes of the JESSI shit

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

pub static EMBEDDED: AtomicBool = AtomicBool::new(false);

pub fn fatal_exit(code: i32) -> ! {
    if EMBEDDED.load(Ordering::Acquire) {
        crate::SERVER_EXIT_CODE.store(code, Ordering::Release);
        crate::stop_server();
        loop {
            std::thread::park();
        }
    }
    std::process::exit(code)
}

pub struct PermissionPrompt<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub permissions: Vec<(&'a str, &'static str)>,
}

pub type PermissionPromptHook = Box<dyn Fn(&PermissionPrompt<'_>) -> Option<bool> + Send + Sync>;

pub static PERMISSION_PROMPT_HOOK: OnceLock<PermissionPromptHook> = OnceLock::new();
