// the actual real meat and potatoes of jessi pumpkin

use std::{
    ffi::{CStr, CString, c_char, c_int},
    panic::{self, AssertUnwindSafe},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use pumpkin_config::{LoadConfiguration, PumpkinConfig};
use pumpkin_core::{
    PumpkinServer, SERVER_EXIT_CODE,
    data::VanillaData,
    embed_hooks::{EMBEDDED, PERMISSION_PROMPT_HOOK, PermissionPrompt},
    init_logger,
    plugin::loader::PluginLoader,
    stop_server,
};
use pumpkin_wasm_host::WasmPluginLoader;
use pumpkin_world::chunk::io::converter::upgrade_pump_world;
use tracing::{error, info};

pub const PUMPKIN_ERR_ALREADY_STARTED: c_int = -1;
pub const PUMPKIN_ERR_BAD_DIRECTORY: c_int = -2;
pub const PUMPKIN_ERR_RUNTIME: c_int = -3;
pub const PUMPKIN_PROMPT_ALLOW: c_int = 1;
pub const PUMPKIN_PROMPT_DENY: c_int = 0;
pub const PUMPKIN_PROMPT_SKIP: c_int = -1;

pub type PermissionPromptFn = unsafe extern "C" fn(
    plugin: *const c_char,
    version: *const c_char,
    permissions: *const c_char,
) -> c_int;

static STARTED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub extern "C" fn pumpkin_set_permission_prompt(callback: Option<PermissionPromptFn>) {
    let Some(callback) = callback else { return };
    let _ = PERMISSION_PROMPT_HOOK.set(Box::new(move |request: &PermissionPrompt<'_>| {
        let permissions = request
            .permissions
            .iter()
            .map(|(permission, description)| format!("{permission}\t{description}"))
            .collect::<Vec<_>>()
            .join("\n");
        let name = CString::new(request.name).ok()?;
        let version = CString::new(request.version).ok()?;
        let permissions = CString::new(permissions).ok()?;

        match unsafe { callback(name.as_ptr(), version.as_ptr(), permissions.as_ptr()) } {
            PUMPKIN_PROMPT_ALLOW => Some(true),
            PUMPKIN_PROMPT_DENY => Some(false),
            _ => None,
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pumpkin_run(dir: *const c_char) -> c_int {
    if dir.is_null() {
        return PUMPKIN_ERR_BAD_DIRECTORY;
    }
    let Ok(dir) = unsafe { CStr::from_ptr(dir) }.to_str() else {
        return PUMPKIN_ERR_BAD_DIRECTORY;
    };
    if std::env::set_current_dir(dir).is_err() {
        return PUMPKIN_ERR_BAD_DIRECTORY;
    }
    if STARTED.swap(true, Ordering::AcqRel) {
        return PUMPKIN_ERR_ALREADY_STARTED;
    }
    EMBEDDED.store(true, Ordering::Release);

    panic::catch_unwind(AssertUnwindSafe(run)).unwrap_or(PUMPKIN_ERR_RUNTIME)
}

#[unsafe(no_mangle)]
pub extern "C" fn pumpkin_stop() {
    stop_server();
}

fn run() -> c_int {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("Rayon-Worker-{i}"))
        .build_global();

    panic::set_hook(Box::new(|info| {
        eprintln!("Pumpkin panicked: {info}");
        stop_server();
    }));

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("Failed to start the Pumpkin async runtime: {err}");
            return PUMPKIN_ERR_RUNTIME;
        }
    };

    let code = runtime.block_on(serve());
    runtime.shutdown_background();
    code
}

async fn serve() -> c_int {
    let time = Instant::now();
    let exec_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let config = PumpkinConfig::load(&exec_dir);
    let vanilla_data = VanillaData::load();
    init_logger(&config.advanced);

    info!("Starting Pumpkin");

    let world_dir = exec_dir.join(config.basic.get_world_path());
    match tokio::task::spawn_blocking(move || upgrade_pump_world(&world_dir)).await {
        Ok(Ok(stats)) if stats.chunks_converted > 0 => info!(
            "Upgraded {} legacy .pump chunk(s) across {} region(s)",
            stats.chunks_converted, stats.regions_converted
        ),
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            error!("Failed to upgrade legacy .pump chunks: {err}");
            return 1;
        }
        Err(err) => {
            error!("Legacy .pump upgrade task panicked: {err}");
            return 1;
        }
    }

    let plugin_loaders: Vec<Arc<dyn PluginLoader>> = vec![Arc::new(WasmPluginLoader::new(
        config.advanced.plugins.verify_signatures,
    ))];

    let server = match PumpkinServer::new(
        config.basic,
        config.advanced,
        config.telemetry,
        vanilla_data,
        plugin_loaders,
        true,
    )
    .await
    {
        Ok(server) => server,
        Err(err) => {
            error!("{err}");
            return 1;
        }
    };
    let plugin_wait_time = server.init_plugins().await;

    info!(
        "Started server, took {}ms",
        time.elapsed().saturating_sub(plugin_wait_time).as_millis()
    );
    info!("Server is running.");

    server.start().await;

    info!("The server has stopped.");
    SERVER_EXIT_CODE.load(Ordering::Acquire)
}
