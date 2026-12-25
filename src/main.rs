// SPDX-License-Identifier: GPL-3.0-only
//
// Based on niri, copyright Ivan Molodetskikh and the niri contributors,
// distributed under the GNU General Public License version 3 or later.
// Modified for synoik in 2026.

#[macro_use]
extern crate tracing;

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, IsTerminal as _, Write};
use std::os::fd::FromRawFd;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::{env, mem, thread};

use calloop::EventLoop;
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use clap_complete_nushell::Nushell;
use sd_notify::NotifyState;
use smithay::reexports::wayland_server::Display;
use synoik::backend::BackendMode;
use synoik::cli::{Cli, CompletionShell, HeadlessOutput, Sub};
use synoik::ipc::client::handle_msg;
use synoik::synoik::{State, WaylandSocket};
use synoik::utils::spawning::{
    spawn, spawn_sh, store_and_increase_nofile_rlimit, CHILD_DISPLAY, CHILD_ENV,
    REMOVE_ENV_RUST_BACKTRACE, REMOVE_ENV_RUST_LIB_BACKTRACE,
};
use synoik::utils::{cause_panic, version, xwayland, IS_SYSTEMD_SERVICE};
use synoik::{dbus, frame_log};
use synoik_config::Config;
use synoik_ipc::socket::SOCKET_PATH_ENV;
use tracing_subscriber::EnvFilter;

const DEFAULT_LOG_FILTER: &str = "synoik=debug,smithay::backend::renderer::gles=error";

#[cfg(feature = "profile-with-tracy-allocations")]
#[global_allocator]
static GLOBAL: tracy_client::ProfiledAllocator<std::alloc::System> =
    tracy_client::ProfiledAllocator::new(std::alloc::System, 100);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything allocates big or spawns a thread: see the function.
    synoik::utils::memory::configure_allocator();
    synoik::gnome::init_collation();

    // Set backtrace defaults if not set.
    if env::var_os("RUST_BACKTRACE").is_none() {
        env::set_var("RUST_BACKTRACE", "1");
        REMOVE_ENV_RUST_BACKTRACE.store(true, Ordering::Relaxed);
    }
    if env::var_os("RUST_LIB_BACKTRACE").is_none() {
        env::set_var("RUST_LIB_BACKTRACE", "0");
        REMOVE_ENV_RUST_LIB_BACKTRACE.store(true, Ordering::Relaxed);
    }

    // Before ANY thread is spawned, so every one of them inherits the mask — a
    // thread that does not block these takes the signal instead of the signalfd,
    // and the default action for all of them is to kill the process. That is not
    // hypothetical: the `log-writer` thread below used to be created first, and it
    // swallowed SIGUSR1 (the frame-log dump) straight into a silent exit. The same
    // race applied to SIGINT/SIGTERM, where it would have skipped the clean
    // shutdown path.
    synoik::utils::signals::block_early().unwrap();

    // Log through a writer thread, so emitting a line is a channel send instead of a `write(2)`.
    //
    // Under systemd our stderr is a journald socket, and writing to it blocks whenever journald
    // is behind — on a thread that has 16.67 ms to hand a frame to KMS. Measured at a realistic
    // 60 Hz it is only ~26 µs (p99 112 µs, worst 714 µs over 30 s), so this is not about the
    // steady-state cost; it is that the cost is *unbounded* under backpressure, and that the
    // `io::stderr()` lock serializes the compositor thread against every service thread we
    // deliberately moved off it. `SYNOIK_FRAME_LOG` also makes this per-frame, which means the
    // instrument was perturbing the very runs we take decisions from.
    //
    // Lossy: on overflow a line is dropped rather than the compositor stalled. Drops are counted
    // and reported by the frame-log summary (`frame_log::watch_dropped_lines`) — a hole in this
    // log has to announce itself, or an absent frame line reads as a frame that never happened.
    // `SYNOIK_LOG_BLOCKING=1` swaps in backpressure for when a run must not lose anything.
    let blocking = env::var_os("SYNOIK_LOG_BLOCKING").is_some();
    let (writer, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        // ~16k lines of slack. At the ~120 lines/s a fully instrumented session produces that is
        // over two minutes of buffer, which is far more journald hiccup than we have ever seen;
        // the cap exists so a runaway logger cannot grow without bound.
        .buffered_lines_limit(16_384)
        .lossy(!blocking)
        .thread_name("log-writer")
        .finish(io::stderr());
    // Held to the end of `main`: dropping the guard shuts the writer thread down and flushes what
    // is queued. Bound to a name rather than `_`, which would drop it here and take the log with
    // it. Note this cannot flush on `abort` — a crash loses whatever is still queued, which is the
    // price of not blocking.
    let _log_guard = guard;
    frame_log::watch_dropped_lines(writer.error_counter());

    let directives = env::var("RUST_LOG").unwrap_or_else(|_| DEFAULT_LOG_FILTER.to_owned());
    let env_filter = EnvFilter::builder().parse_lossy(directives);
    tracing_subscriber::fmt()
        .compact()
        .with_writer(writer)
        .with_env_filter(env_filter)
        // Colour for a terminal only: journald stores a line with escapes as a byte array, which
        // `journalctl` shows as a blob and every reader of `-o json` has to decode.
        .with_ansi(io::stderr().is_terminal())
        .with_ansi_sanitization(false)
        .init();

    if env::var_os("NOTIFY_SOCKET").is_some() {
        IS_SYSTEMD_SERVICE.store(true, Ordering::Relaxed);

        #[cfg(not(feature = "systemd"))]
        warn!(
            "running as a systemd service, but systemd support is compiled out. \
             Are you sure you did not forget to set `--features systemd`?"
        );
    }

    let mut cli = Cli::parse();
    // The greeter is a session of its own (its user's manager and bus), in gnome-shell's `gdm`
    // session mode (greeter.md §4).
    cli.session |= cli.greeter;

    if cli.session {
        // If we're starting as a session, assume that the intention is to start on a TTY unless
        // this is a WSL environment. Remove DISPLAY, WAYLAND_DISPLAY or WAYLAND_SOCKET from our
        // environment if they are set: they'd be inherited by everything we spawn, pointing our
        // own clients at whatever display we were launched from. (They also used to select the
        // winit backend, which no longer exists.)
        if env::var_os("WSL_DISTRO_NAME").is_none() {
            if env::var_os("DISPLAY").is_some() {
                warn!("running as a session but DISPLAY is set, removing it");
                env::remove_var("DISPLAY");
            }
            if env::var_os("WAYLAND_DISPLAY").is_some() {
                warn!("running as a session but WAYLAND_DISPLAY is set, removing it");
                env::remove_var("WAYLAND_DISPLAY");
            }
            if env::var_os("WAYLAND_SOCKET").is_some() {
                warn!("running as a session but WAYLAND_SOCKET is set, removing it");
                env::remove_var("WAYLAND_SOCKET");
            }
        }

        // The current desktop drives xdg-desktop-portal backend selection and
        // gio's per-session GSettings defaults (e.g. `[org.gnome.mutter:GNOME]`
        // enables edge-tiling). Keep whatever the session manager set — GDM
        // exports the session file's DesktopNames, "GNOME" for the GNOME
        // session we replace gnome-shell in — and present as GNOME otherwise.
        if env::var_os("XDG_CURRENT_DESKTOP").is_none() {
            env::set_var("XDG_CURRENT_DESKTOP", "GNOME");
        }
        // Ensure the session type is set to Wayland for xdg-autostart and Qt apps.
        env::set_var("XDG_SESSION_TYPE", "wayland");
    }

    // Handle subcommands.
    if let Some(subcommand) = cli.subcommand {
        // These are short-lived clients, not the compositor: they spawn no threads,
        // install no signalfd, and have no clean-shutdown path to protect. Leaving
        // them under the compositor's mask makes Ctrl-C do nothing at all — which
        // matters most in exactly the case you would use it, a `synoik msg` blocked
        // on the socket of a wedged compositor.
        synoik::utils::signals::unblock_all().unwrap();

        match subcommand {
            Sub::Msg { msg, json } => {
                handle_msg(msg, json)?;
                return Ok(());
            }
            Sub::SystemCompositor { card, socket } => {
                synoik::system_compositor::outer::run(card, socket)?;
                return Ok(());
            }
            Sub::Panic => cause_panic(),
            Sub::Completions { shell } => {
                match shell {
                    CompletionShell::Nushell => {
                        clap_complete::generate(
                            Nushell,
                            &mut Cli::command(),
                            "synoik",
                            &mut io::stdout(),
                        );
                    }
                    other => {
                        let generator = Shell::try_from(other).unwrap();
                        clap_complete::generate(
                            generator,
                            &mut Cli::command(),
                            "synoik",
                            &mut io::stdout(),
                        );
                    }
                }
                return Ok(());
            }
        }
    }

    // Avoid starting Tracy for the `synoik msg` code path since starting/stopping Tracy is a bit
    // slow.
    tracy_client::Client::start();

    info!("starting version {}", &version());

    // There is no config file: everything the compositor is configured by now lives in
    // GSettings (see `src/gnome.rs`), and the rest is compiled in. The exception is the debug
    // toggles, which the `debug {}` block used to carry and which now come from the environment.
    let mut config = Config {
        debug: synoik_config::Debug::from_env(),
        ..Config::default()
    };

    let spawn_at_startup = mem::take(&mut config.spawn_at_startup);
    let spawn_sh_at_startup = mem::take(&mut config.spawn_sh_at_startup);
    *CHILD_ENV.write().unwrap() = mem::take(&mut config.environment);

    store_and_increase_nofile_rlimit();

    // Read the fonts off the disk while the event loop, the display and the backend are being
    // built, so the first frame does not pay for it. Detached on purpose: nothing waits on the
    // result, and if it has not finished by the first shape that call simply does the work itself.
    // That last part is load-bearing rather than incidental — making the first shape wait for this
    // thread instead moved 310ms into time-to-first-frame on the live seat.
    thread::Builder::new()
        .name("font prewarm".to_owned())
        .spawn(synoik_vk::text::prewarm)
        .map_err(|err| warn!("error spawning the font prewarm thread: {err:?}"))
        .ok();

    // Create the main event loop.
    let mut event_loop = EventLoop::<State>::try_new().unwrap();

    // Handle Ctrl+C and other signals.
    synoik::utils::signals::listen(&event_loop.handle());

    // Create the compositor.
    let display = Display::new().unwrap();

    // Increase the buffer size so that it's harder to crash a frozen client with a 1000 Hz mouse.
    set_default_max_buffer_size(&display, 1024 * 1024);

    let mode = if cli.headless {
        BackendMode::Headless
    } else if env::var_os(synoik::system_compositor::protocol::SOCKET_ENV).is_some() {
        BackendMode::Nested
    } else {
        BackendMode::Auto
    };
    let mut state = State::new(
        config,
        event_loop.handle(),
        event_loop.get_signal(),
        display,
        mode,
        match &cli.wayland_display {
            Some(name) => WaylandSocket::Named(name.clone()),
            None => WaylandSocket::Auto,
        },
        cli.session,
        cli.greeter,
    )
    .unwrap();
    if cli.greeter {
        state.show_greeter_dialog();
    }

    if cli.headless {
        // A renderer lets clients actually draw (and screencasting work), but
        // isn't required for driving the compositor logic over IPC.
        if let Err(err) = state.backend.headless().add_renderer() {
            warn!("error creating headless renderer, running without one: {err:?}");
        }
        // With a renderer there can be a dmabuf global, which is what lets a client present
        // through the GPU instead of shm — the difference between a headless screenshot that
        // shows window contents and one that shows a hole where the window is.
        let synoik = &mut state.synoik;
        state.backend.headless().add_dmabuf_global(synoik);
        // `--output WxH[@scale]`, repeatable, sizes the virtual outputs. The headless backend
        // advertises exactly one (custom) mode per output, so `synoik msg output … mode` cannot
        // reach any other shape — and chrome that adapts to the canvas has to be judged on a
        // canvas, at the mode+scale of the display being reproduced.
        let outputs = if cli.outputs.is_empty() {
            vec![HeadlessOutput {
                width: 1920,
                height: 1080,
                scale: None,
            }]
        } else {
            cli.outputs.clone()
        };
        for (i, out) in outputs.iter().enumerate() {
            let n = u8::try_from(i + 1).expect("at most 255 headless outputs");
            let synoik = &mut state.synoik;
            state
                .backend
                .headless()
                .add_output(synoik, n, (out.width, out.height));
            // Through the same path `synoik msg output … scale` takes, so a scale set at startup
            // and one set at runtime cannot disagree — and neither can be undone by the
            // monitors.xml store the reload consults.
            if let Some(scale) = out.scale {
                state.apply_transient_output_config(
                    &format!("headless-{n}"),
                    synoik_ipc::OutputAction::Scale {
                        scale: synoik_ipc::ScaleToSet::Specific(scale),
                    },
                );
            }
        }
    }

    // Set WAYLAND_DISPLAY for children.
    let socket_name = state.synoik.socket_name.as_deref().unwrap();
    env::set_var("WAYLAND_DISPLAY", socket_name);
    info!(
        "listening on Wayland socket: {}",
        socket_name.to_string_lossy()
    );

    // Set SYNOIK_SOCKET for children.
    if let Some(ipc) = &state.synoik.ipc_server {
        let socket_path = ipc.socket_path.as_deref().unwrap();
        env::set_var(SOCKET_PATH_ENV, socket_path);
        info!("IPC listening on: {}", socket_path.to_string_lossy());
    }

    // Setup xwayland-satellite integration. Not headless: the X11 sockets live in the *shared*
    // `/tmp/.X11-unix`, so concurrent headless instances (and the developer's own session) would
    // be competing for display numbers, and the satellite is a child process a test rig would
    // then have to reap. A headless run has no X11 clients to serve -- unless someone is driving
    // one by hand, which is the only way to exercise the X11 selection bridge without a seat.
    if !cli.headless || state.synoik.config.borrow().debug.xwayland_in_headless {
        xwayland::satellite::setup(&mut state);
    }
    if let Some(satellite) = &state.synoik.satellite {
        let name = satellite.display_name();
        *CHILD_DISPLAY.write().unwrap() = Some(name.to_owned());
        env::set_var("DISPLAY", name);
        info!("listening on X11 socket: {name}");
    } else {
        // Avoid spawning children in the host X11.
        env::remove_var("DISPLAY");
    }

    if cli.session {
        // We're starting as a session. Import our variables.
        import_environment();

        // Inhibit power key handling so we can suspend on it.
        if !state
            .synoik
            .config
            .borrow()
            .input
            .disable_power_key_handling
        {
            if let Err(err) = state.synoik.inhibit_power_key() {
                warn!("error inhibiting power key: {err:?}");
            }
        }
    }

    dbus::DBusServers::start(&mut state, cli.session);
    state.synoik.reload_search_providers();

    // Default-sink volume/mute for the panel indicator + QS slider, from PipeWire.
    // The connection's loop is driven on the compositor's calloop; skip in headless
    // (IPC-only) runs unless asked for, since a headless harness with its own PipeWire daemon is
    // the only way to exercise this against a live daemon. The watcher connects — and reconnects,
    // across daemon restarts — on its own.
    #[cfg(feature = "pipewire")]
    if !cli.headless || state.synoik.config.borrow().debug.audio_in_headless {
        let pw = synoik::pipewire_audio::start(&event_loop.handle());
        state.synoik.audio_backend = Some(Box::new(pw));
    }
    #[cfg(feature = "audio")]
    if !cli.headless || state.synoik.config.borrow().debug.audio_in_headless {
        state.synoik.sound_player = Some(Box::new(synoik::sound_player::PwSoundPlayer::new()));
    }

    if cli.session {
        state.synoik.a11y.start();
        // A user session opens with GNOME's startup animation; the greeter's is its panel's
        // (`layout.js:796-809`).
        state.synoik.startup_animation_pending = !cli.greeter;
    }

    if env::var_os("SYNOIK_DISABLE_SYSTEM_MANAGER_NOTIFY").is_none_or(|x| x != "1") {
        // Notify systemd we're ready.
        if let Err(err) = sd_notify::notify(&[NotifyState::Ready]) {
            warn!("error notifying systemd: {err:?}");
        };

        // Send ready notification to the NOTIFY_FD file descriptor.
        if let Err(err) = notify_fd() {
            warn!("error notifying fd: {err:?}");
        }
    }

    // Spawn commands from cli and auto-start.
    spawn(cli.command, None);

    for elem in spawn_at_startup {
        spawn(elem.command, None);
    }
    for elem in spawn_sh_at_startup {
        spawn_sh(elem.command, None);
    }

    // Run the compositor.
    //
    // A loop error is reported rather than panicked on, so that the shutdown below still runs: a
    // panic here would skip the session save, which is the one exit route that loses state without
    // the user having done anything to deserve it. The exit status still reflects the failure.
    let outcome = event_loop.run(None, &mut state, |state| state.refresh_and_flush_clients());
    if let Err(err) = &outcome {
        error!("event loop error, shutting down: {err:?}");
    }

    // The debounced session-store write is up to three seconds behind; a clean exit must not lose
    // it. A SIGKILL still does, exactly as it does for mutter.
    state.save_session_toplevels_still_mapped();
    state.synoik.flush_session_store();
    state.synoik.flush_workspace_names();

    outcome?;
    Ok(())
}

fn import_environment() {
    let variables = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        SOCKET_PATH_ENV,
    ]
    .join(" ");

    let mut init_system_import = String::new();
    if cfg!(feature = "systemd") {
        write!(
            init_system_import,
            "systemctl --user import-environment {variables};"
        )
        .unwrap();
    }
    if cfg!(feature = "dinit") {
        write!(init_system_import, "dinitctl setenv {variables};").unwrap();
    }

    let rv = Command::new("/bin/sh")
        .args([
            "-c",
            &format!(
                "{init_system_import}\
                 hash dbus-update-activation-environment 2>/dev/null && \
                 dbus-update-activation-environment {variables}"
            ),
        ])
        .spawn();
    // Wait for the import process to complete, otherwise services will start too fast without
    // environment variables available.
    match rv {
        Ok(mut child) => match child.wait() {
            Ok(status) => {
                if !status.success() {
                    warn!("import environment shell exited with {status}");
                }
            }
            Err(err) => {
                warn!("error waiting for import environment shell: {err:?}");
            }
        },
        Err(err) => {
            warn!("error spawning shell to import environment: {err:?}");
        }
    }
}

fn notify_fd() -> anyhow::Result<()> {
    let fd = match env::var("NOTIFY_FD") {
        Ok(notify_fd) => notify_fd.parse()?,
        Err(env::VarError::NotPresent) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    env::remove_var("NOTIFY_FD");
    // SAFETY: whoever set `NOTIFY_FD` opened the descriptor for us to own. The variable is removed,
    // so it is taken once.
    let mut notif = unsafe { File::from_raw_fd(fd) };
    notif.write_all(b"READY=1\n")?;
    Ok(())
}

// The wayland-server crate has set_default_max_buffer_size() under a libwayland_1_23 feature, but
// this hard-requires libwayland-server >= 1.23 which is not present on e.g. Ubuntu 24.04. Since
// calling this is an optional enhancement, do it optionally at runtime.
fn set_default_max_buffer_size(display: &Display<State>, size: usize) {
    use std::ffi::c_void;

    // SAFETY: the names end in a NUL. A symbol of this name has the type that wayland-server-core.h
    // gives it, which is `func`'s, and `display` is alive for the call. The library stays
    // loaded after `dlclose`, as wayland-rs holds it too.
    unsafe {
        // RTLD_NOLOAD ensures we only get a handle to the libwayland-server that wayland-rs has
        // already loaded into this process, rather than potentially pulling in a different copy.
        let lib = libc::dlopen(
            c"libwayland-server.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_NOLOAD,
        );
        if lib.is_null() {
            // It's not really expected that this can happen, maybe if some distro changes the
            // library name?
            warn!("cannot set default max buffer size: libwayland-server.so.0 is not loaded");
            return;
        }

        let sym = libc::dlsym(lib, c"wl_display_set_default_max_buffer_size".as_ptr());
        if sym.is_null() {
            // Expected on libwayland-server < 1.23.
            trace!("wl_display_set_default_max_buffer_size is missing; skipping");
        } else {
            let func: unsafe extern "C" fn(*mut c_void, libc::size_t) = std::mem::transmute(sym);
            let display_ptr = display.handle().backend_handle().display_ptr();
            func(display_ptr.cast(), size);
        }

        libc::dlclose(lib);
    }
}
