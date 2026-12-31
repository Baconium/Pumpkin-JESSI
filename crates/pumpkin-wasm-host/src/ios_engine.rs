use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    io, ptr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use wasmtime::{Config, CustomCodeMemory};

const PAGE_SIZE: usize = 16 << 10;
const PREPARE_CHUNK: usize = 1 << 20;

const CS_OPS_STATUS: c_uint = 0;
const CS_DEBUGGED: u32 = 0x1000_0000;
const P_TRACED: i32 = 0x800;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const PROT_EXEC: c_int = 4;
const MAP_PRIVATE_ANON: c_int = 0x1002;
const MAP_FIXED: c_int = 0x10;
const WNOHANG: c_int = 1;
const SIGKILL: c_int = 9;
const VM_FLAGS_ANYWHERE: c_int = 1;
const VM_INHERIT_NONE: c_uint = 2;

unsafe extern "C" {
    static mach_task_self_: c_uint;
    fn getpid() -> c_int;
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn _exit(code: c_int) -> !;
    fn csops(pid: c_int, ops: c_uint, out: *mut c_void, size: usize) -> c_int;
    fn sysctl(
        name: *mut c_int,
        name_len: c_uint,
        old: *mut c_void,
        old_len: *mut usize,
        new: *mut c_void,
        new_len: usize,
    ) -> c_int;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_len: *mut usize,
        new: *mut c_void,
        new_len: usize,
    ) -> c_int;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn vm_remap(
        target_task: c_uint,
        target: *mut usize,
        size: usize,
        mask: usize,
        flags: c_int,
        src_task: c_uint,
        src: usize,
        copy: c_int,
        cur_protection: *mut c_int,
        max_protection: *mut c_int,
        inheritance: c_uint,
    ) -> c_int;
    fn vm_protect(task: c_uint, addr: usize, size: usize, set_max: c_int, prot: c_int) -> c_int;
    fn vm_deallocate(task: c_uint, addr: usize, size: usize) -> c_int;
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)] // if jit is somehow unavailable, something has gone severely wrong dude. literally how are you even running the server
enum Jit {
    Direct,
    ViaDebugger,
    Unavailable,
}

fn jit() -> Jit {
    static JIT: OnceLock<Jit> = OnceLock::new();
    *JIT.get_or_init(|| {
        let jit = detect_jit();
        if jit == Jit::Unavailable {
            tracing::warn!("you have somehow managed to get the pumpkinmc server to run jitless. how you did this is beyond me. the interpreter is never intended to be used, but congrats dude. you've somehow managed to find a tiny fucking edge case that somehow lets you run pumpkin without letting you load plugins with jit. your reward is that plugins will run slow. congrats.");
        } else {
            tracing::info!("JIT enabled for plugins");
        }
        jit
    })
}

fn detect_jit() -> Jit {
    if cfg!(target_abi = "sim") {
        return Jit::Direct;
    }
    if !is_debugged() {
        return if generated_code_runs_in_child() {
            Jit::Direct
        } else {
            Jit::Unavailable
        };
    }
    if needs_debugger() {
        return match map_executable(ptr::null_mut(), PAGE_SIZE) {
            Ok(page) => {
                let prepared = prepare(page, PAGE_SIZE);
                unsafe { munmap(page.cast(), PAGE_SIZE) };
                if prepared.is_ok() {
                    Jit::ViaDebugger
                } else {
                    Jit::Unavailable
                }
            }
            Err(_) => Jit::Unavailable,
        };
    }
    Jit::Direct
}

fn is_debugged() -> bool {
    let mut flags = 0u32;
    let result = unsafe {
        csops(
            getpid(),
            CS_OPS_STATUS,
            (&raw mut flags).cast(),
            size_of::<u32>(),
        )
    };
    result == 0 && flags & CS_DEBUGGED != 0
}

fn generated_code_runs_in_child() -> bool {
    const ANSWER: c_int = 42;
    const CODE: [u8; 8] = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];

    let child = unsafe { fork() };
    if child == 0 {
        let mut code = [0; PAGE_SIZE];
        code[..CODE.len()].copy_from_slice(&CODE);
        let answer = map_executable(ptr::null_mut(), PAGE_SIZE)
            .and_then(|page| write_code(page, &code).map(|()| page))
            .and_then(|page| allow_unsigned(page, PAGE_SIZE).map(|()| page))
            .map_or(1, |page| {
                unsafe { std::mem::transmute::<*mut u8, extern "C" fn() -> c_int>(page)() }
            });
        unsafe { _exit(answer) };
    }
    if child < 0 {
        return false;
    }
    let mut status = 0;
    for _ in 0..200 {
        match unsafe { waitpid(child, &raw mut status, WNOHANG) } {
            0 => std::thread::sleep(Duration::from_millis(10)),
            pid => return pid == child && status == ANSWER << 8,
        }
    }   
    unsafe {
        kill(child, SIGKILL);
        waitpid(child, &raw mut status, 0);
    }
    false
}

fn sysctl_string(name: &CStr) -> Option<String> {
    let mut value = [0u8; 64];
    let mut len = value.len();
    let result = unsafe {
        sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let value = CStr::from_bytes_until_nul(&value).ok()?;
    Some(value.to_str().ok()?.to_owned())
}

fn needs_debugger() -> bool {
    let major = sysctl_string(c"kern.osproductversion")
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .unwrap_or(u32::MAX);
    if major < 26 {
        return false;
    }
    let preboot = std::fs::read_dir("/private/preboot")
        .ok()
        .and_then(|entries| {
            entries
                .flatten()
                .find(|entry| entry.file_name().len() == 96)
        });
    if let Some(entry) = preboot {
        return entry
            .path()
            .join("usr/standalone/firmware/FUD/Ap,TrustedExecutionMonitor.img4")
            .exists();
    }
    sysctl_string(c"hw.machine").is_none_or(|machine| model_has_txm(&machine, major))
}

fn model_has_txm(machine: &str, ios_major: u32) -> bool {
    if ios_major >= 27 {
        return machine != "iPad8,11" && machine != "iPad8,12";
    }
    let (numbers, first_with_txm) = machine.strip_prefix("iPad").map_or_else(
        || (machine.trim_start_matches("iPhone"), 14.2),
        |numbers| (numbers, 14.5),
    );
    numbers
        .replace(',', ".")
        .parse::<f64>()
        .map_or(true, |model| model >= first_with_txm)
}

fn is_debugger_attached() -> bool {
    let mut name = [1, 14, 1, unsafe { getpid() }];
    let mut info = [0i32; 648 / size_of::<i32>()];
    let mut len = size_of_val(&info);
    let result = unsafe {
        sysctl(
            name.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    result == 0 && info[8] & P_TRACED != 0
}

fn map_executable(addr: *mut u8, len: usize) -> io::Result<*mut u8> {
    let fixed = if addr.is_null() { 0 } else { MAP_FIXED };
    let map = unsafe {
        mmap(
            addr.cast(),
            len,
            PROT_READ | PROT_EXEC,
            MAP_PRIVATE_ANON | fixed,
            -1,
            0,
        )
    };
    if map.addr() == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(map.cast())
}

fn prepare(start: *mut u8, len: usize) -> io::Result<()> {
    for offset in (0..len).step_by(PREPARE_CHUNK) {
        if !is_debugger_attached() {
            return Err(io::Error::other(
                "the JIT debugger is no longer attached; restart the server to load this plugin",
            ));
        }
        let chunk = start.wrapping_add(offset).addr();
        let mut answer = chunk;
        unsafe {
            std::arch::asm!(
                "brk #0xf00d",
                inout("x0") answer,
                in("x1") PREPARE_CHUNK.min(len - offset),
                in("x16") 1usize,
            );
        }
        if answer != chunk {
            return Err(io::Error::other(
                "the debugger done goofed (didn't create executable memory)",
            ));
        }
    }
    Ok(())
}

fn check_kernel(result: c_int, what: &str) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what} failed with {result}")))
    }
}

fn write_code(start: *mut u8, code: &[u8]) -> io::Result<()> {
    let (mut alias, mut current, mut max) = (0, 0, 0);
    unsafe {
        let task = mach_task_self_;
        check_kernel(
            vm_remap(
                task,
                &raw mut alias,
                code.len(),
                0,
                VM_FLAGS_ANYWHERE,
                task,
                start.addr(),
                0,
                &raw mut current,
                &raw mut max,
                VM_INHERIT_NONE,
            ),
            "vm_remap",
        )?;
        let writable = check_kernel(
            vm_protect(task, alias, code.len(), 0, PROT_READ | PROT_WRITE),
            "vm_protect",
        );
        if writable.is_ok() {
            ptr::copy_nonoverlapping(
                code.as_ptr(),
                ptr::with_exposed_provenance_mut(alias),
                code.len(),
            );
        }
        vm_deallocate(task, alias, code.len());
        writable?;
        sys_icache_invalidate(start.cast(), code.len());
    }
    Ok(())
}

/// I hate you apple.
fn allow_unsigned(start: *mut u8, len: usize) -> io::Result<()> {
    for prot in [PROT_READ, PROT_READ | PROT_EXEC] {
        if unsafe { mprotect(start.cast(), len, prot) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

struct IosCodeMemory(Jit);

impl CustomCodeMemory for IosCodeMemory {
    fn required_alignment(&self) -> usize {
        PAGE_SIZE
    }
    fn publish_executable(&self, ptr: *const u8, len: usize) -> wasmtime::Result<()> {
        let code = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        let start = map_executable(ptr.cast_mut(), len)?;
        if self.0 == Jit::ViaDebugger {
            prepare(start, len)?;
        }
        write_code(start, &code)?;

        if self.0 != Jit::ViaDebugger {
            allow_unsigned(start, len)?;
        }
        Ok(())
    }

    fn unpublish_executable(&self, _ptr: *const u8, _len: usize) -> wasmtime::Result<()> {
        Ok(())
    }
}

pub fn configure(config: &mut Config) -> wasmtime::Result<()> {
    let jit = jit();
    if jit == Jit::Unavailable {
        config.target("pulley64")?;
    } else {
        config.with_custom_code_memory(Some(Arc::new(IosCodeMemory(jit))));
        config.signals_based_traps(false);
    }
    config.memory_reservation(64 << 20);
    config.memory_guard_size(64 << 10);
    config.memory_reservation_for_growth(16 << 20);
    config.gc_heap_reservation(64 << 20);
    config.gc_heap_guard_size(64 << 10);
    config.gc_heap_reservation_for_growth(16 << 20);
    Ok(())
}
