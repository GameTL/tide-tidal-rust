// A release build on Windows is a GUI program: no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod alerts;
mod controller;
mod logfile;
mod mem;
mod platform;
mod queue;
mod search;
mod signal;
mod update;
mod vault_key;
mod volumes;
#[cfg(target_os = "macos")]
mod window_state;
mod zoom;

use std::path::PathBuf;
use std::time::Duration;

use slint::ComponentHandle;
use tide_api::TidalService;
use tide_audio::{AudioPlayer, TrackQueueItem};
use tide_cache::{AudioCache, MetadataCache};
use tide_macos::MacMediaControls;

use controller::{Ctx, QUALITY_KEY, Ui, on_ui};

slint::include_modules!();

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    platform::destroy_window_on_hide();
    {
        use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_timer(alerts::LocalTimer)
                    .with_filter(filter),
            )
            // The debug panel's log tail; errors also surface as the in-app alert.
            .with(alerts::AlertLayer.with_filter(alerts::panel_filter()))
            // The same lines on disk, so a problem can be looked up afterwards.
            .with(logfile::LogFile::open().map(|file| {
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_timer(alerts::LocalDateTimer)
                    .with_writer(file)
                    .with_filter(alerts::panel_filter())
            }))
            .init();
    }

    let args: Vec<String> = std::env::args().collect();
    // `--snapshot <dir> [--play]` runs the GUI through a scripted tour and saves PNGs.
    let snapshot_dir = args
        .iter()
        .position(|a| a == "--snapshot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    if args.len() > 1 && snapshot_dir.is_none() {
        return run_cli(args).await;
    }

    #[cfg(windows)]
    let Some(_instance) = platform::claim_instance()? else {
        return Ok(());
    };

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        log = ?logfile::path(),
        "Starting TIDE..."
    );
    let service = TidalService::with_device_auth()?;
    let has_session = service.is_authenticated();
    let ctx = Ctx::new(service)?;
    restore_output_on_exit(&ctx);
    platform::configure_backend();
    let fancy = controller::fancy_animation_override()
        .unwrap_or(ctx.settings.read().unwrap().fancy_animation);
    platform::apply_memory_profile(!fancy);
    platform::set_glass_choice(ctx.settings.read().unwrap().glass);

    let main_window = MainWindow::new()?;
    main_window.global::<App>().set_glass(platform::glass_wanted());
    platform::configure_input(main_window.window(), ctx.clone());
    #[cfg(target_os = "macos")]
    {
        platform::install_reopen_handler();
        platform::install_window_animation();
        platform::install_quit_animation();
    }
    let ui = Ui::install(&main_window, ctx.clone());
    // Register after AppKit and the UI callback target exist, but before boot
    // publishes the restored, paused track to Now Playing.
    match MacMediaControls::new("TIDE", |event| on_ui(move |ui| ui.media_event(event))) {
        Ok(media) => *ctx.media.lock().unwrap() = Some(media),
        Err(e) => tracing::warn!("Could not initialize media controls: {e}"),
    }
    ui.boot(has_session);
    ui.start_token_refresh();
    ui.start_offline_keeper();
    ui.start_downloads();
    ui.start_update_checks();

    let ticker = slint::Timer::default();
    let tick_ui = ui.clone();
    let tick_window = main_window.as_weak();
    ticker.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            tick_ui.tick();
            // Follows macOS "Reduce transparency" while the app runs.
            if let Some(window) = tick_window.upgrade() {
                let app = window.global::<App>();
                let glass = platform::glass_wanted();
                if app.get_glass() != glass {
                    app.set_glass(glass);
                    app.set_liquid_glass(glass);
                }
            }
        },
    );
    // Keep synced lyrics rolling tightly on beat while Now Playing is open.
    let lyrics_ticker = slint::Timer::default();
    let lyrics_ui = ui.clone();
    lyrics_ticker.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(60),
        move || lyrics_ui.tick_lyrics(),
    );

    if let Some(dir) = snapshot_dir {
        ui.run_snapshot_tour(dir, args.iter().any(|a| a == "--play"));
    }

    #[cfg(target_os = "macos")]
    {
        platform::configure_app_icon();
        platform::configure_menu();
    }
    // On macOS closing the window (⌘W, the close button) only hides it; TIDE keeps
    // playing until ⌘Q, which exits the process from the app menu.
    #[cfg(target_os = "macos")]
    window_state::place_before_show(main_window.window(), &ctx);
    main_window.show()?;
    #[cfg(target_os = "macos")]
    slint::Timer::single_shot(Duration::ZERO, || on_ui(|ui| ui.restore_window()));
    slint::run_event_loop_until_quit()?;
    release_output_now();
    Ok(())
}

/// The context whose output device must be handed back when the process ends.
static EXIT_CTX: std::sync::OnceLock<std::sync::Arc<Ctx>> = std::sync::OnceLock::new();

/// Stop playback, flush the live timestamp, and put the output device back at
/// the sample rate it had before TIDE changed it. Safe to call more than once.
fn release_output_now() {
    if let Some(ctx) = EXIT_CTX.get() {
        #[cfg(target_os = "macos")]
        let _ = window_state::flush(ctx);
        ctx.player.pause();
        if ctx.player.current_id().is_some() {
            ctx.meta
                .update_playback_elapsed(ctx.player.elapsed().as_millis() as u64);
        }
        if ctx.player.release_output() {
            tracing::info!("Restored the output device's original sample rate");
        }
    }
}

/// Make sure the device is handed back however TIDE ends: closing the window,
/// Quit from the menu (which exits the process directly) or Ctrl+C / kill.
fn restore_output_on_exit(ctx: &std::sync::Arc<Ctx>) {
    let _ = EXIT_CTX.set(ctx.clone());

    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }
    extern "C" fn at_exit() {
        // A panic cannot unwind out of an `extern "C"` callback: it would abort
        // the process (a crash report on every Quit). Best effort only here.
        // Run on a fresh thread: by now this thread's thread-locals (which
        // `tracing` writes through) are destroyed, and touching them panics.
        let _ = std::panic::catch_unwind(|| std::thread::spawn(release_output_now).join());
    }
    // SAFETY: `at_exit` is a plain function that stays valid for the whole process.
    unsafe {
        atexit(at_exit);
    }

    #[cfg(not(unix))]
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            // `exit` runs the handler registered above.
            std::process::exit(0);
        }
    });
    #[cfg(unix)]
    tokio::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        // `exit` runs the handler registered above.
        std::process::exit(0);
    });
}

async fn run_cli(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let cmd = args[1].as_str();
    match cmd {
        "--help" | "-h" => {
            println!("TIDE - a pure-Rust desktop player for TIDAL");
            println!("Usage:");
            println!("  TIDE                  Launch the 1:1 Tidal desktop GUI");
            println!("  TIDE --login          Start OAuth2 Device Code login (tidal.com/device)");
            println!("  TIDE --login-pkce     Start OAuth2 PKCE login flow");
            println!("  TIDE --status         Show current login status and cache stats");
            println!("  TIDE --search <query> Search Tidal catalog");
            println!("  TIDE --play <id>      Play track in MAX Hi-Res quality");
            println!("  TIDE --logout         Log out and clear session tokens");
            println!(
                "  TIDE --get <url> [k=v ...]  Print the JSON of a TIDAL API GET ({{me}} = user id)"
            );
            println!("  TIDE --snapshot <dir> [--play]  UI self-test: render each view to PNG");
        }
        "--status" => {
            let session_path = tide_api::default_session_path()?;
            let db_path = tide_cache::default_db_path()?;
            let audio_dir = tide_cache::default_audio_cache_dir()?;

            println!("=== Tidal Rust Status ===");
            println!("Session path:    {}", session_path.display());
            println!("Database path:   {}", db_path.display());
            println!("Audio cache dir: {}", audio_dir.display());

            let mut svc = TidalService::with_device_auth()?;
            if svc.load_session().await.unwrap_or(false) {
                println!("Auth status:     LOGGED IN");
            } else {
                println!("Auth status:     NOT LOGGED IN (run `TIDE --login` to authenticate)");
            }

            let meta = MetadataCache::new()?;
            let favs = meta.get_favorites().unwrap_or_default();
            println!("Cached favorites: {} tracks", favs.len());

            let history = meta.get_recently_played(10).unwrap_or_default();
            println!("Recent plays:     {} tracks", history.len());

            let _audio_cache = AudioCache::new()?;
            let mut audio_count = 0;
            let mut total_bytes = 0u64;
            if let Ok(entries) = std::fs::read_dir(audio_dir) {
                for entry in entries.flatten() {
                    if let Ok(meta) = entry.metadata()
                        && meta.is_file()
                    {
                        audio_count += 1;
                        total_bytes += meta.len();
                    }
                }
            }
            println!(
                "Audio on disk:    {} tracks ({:.2} MB)",
                audio_count,
                total_bytes as f64 / (1024.0 * 1024.0)
            );
        }
        "--login" | "--login-device" => {
            println!("Starting Tidal Device Code Authorization...");
            let mut svc = TidalService::with_device_auth()?;
            let info = svc.start_device_auth().await?;
            println!("\n========================================================");
            println!("  User Code:        {}", info.user_code);
            println!("  Verification URL: {}", info.verification_uri_complete);
            println!("========================================================\n");
            println!("Opening browser for authorization...");
            let _ = open::that(&info.verification_uri_complete);
            println!("Waiting for you to authorize in browser...");
            match svc
                .poll_device_auth(&info.device_code, info.expires_in, info.interval)
                .await
            {
                Ok(user) => {
                    println!("\n Successfully logged in as '{}'!", user);
                    println!(
                        "Session saved to {}",
                        tide_api::default_session_path()?.display()
                    );
                }
                Err(e) => {
                    eprintln!("Authorization failed: {e}");
                }
            }
        }
        "--login-pkce" => {
            println!("Starting Tidal PKCE Authorization...");
            let mut svc = TidalService::new()?;
            let login_url = svc.start_pkce_login()?;
            println!("\nVisit the following URL to log in:");
            println!("{}\n", login_url);
            let _ = open::that(&login_url);
            println!(
                "After logging in, paste the full redirected URL from your browser address bar:"
            );
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let redirect_url = input.trim();
            match svc.finish_pkce_login(redirect_url).await {
                Ok(user) => {
                    println!("\n Successfully logged in as '{}' via PKCE!", user);
                    println!(
                        "Session saved to {}",
                        tide_api::default_session_path()?.display()
                    );
                }
                Err(e) => {
                    eprintln!("PKCE Login failed: {e}");
                }
            }
        }
        // Developer probe: print the JSON of a GET against the TIDAL API.
        "--get" => {
            let Some(url) = args.get(2) else {
                eprintln!("Usage: TIDE --get <url> [key=value ...]");
                return Ok(());
            };
            let mut svc = TidalService::with_device_auth()?;
            if !svc.load_session().await.unwrap_or(false) {
                eprintln!("You are not logged in. Run `TIDE --login` first.");
                return Ok(());
            }
            let api = svc.handle().ok_or("no credentials")?;
            let url = url.replace("{me}", &api.user_id().to_string());
            let params: Vec<(&str, &str)> =
                args[3..].iter().filter_map(|p| p.split_once('=')).collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&api.get(&url, &params).await?)?
            );
        }
        "--logout" => {
            let mut svc = TidalService::with_device_auth()?;
            svc.logout()?;
            println!("Logged out and cleared stored session.");
        }
        "--search" => {
            if args.len() < 3 {
                eprintln!("Usage: TIDE --search <query>");
                return Ok(());
            }
            let query = args[2..].join(" ");
            let mut svc = TidalService::with_device_auth()?;
            if !svc.load_session().await.unwrap_or(false) {
                eprintln!("You are not logged in. Run `TIDE --login` first.");
                return Ok(());
            }
            let api = svc.handle().ok_or("no credentials")?;
            println!("Searching Tidal for: '{}'...", query);
            let mut results = api.search_tracks(&query).await?;
            search::SearchQuery::new(&query).prioritize(&mut results);
            if results.is_empty() {
                println!("No tracks found.");
            } else {
                println!(
                    "\n{:<12} {:<32} {:<24} {:<10} {:<6}",
                    "ID", "TITLE", "ARTIST", "QUALITY", "TIME"
                );
                println!("{}", "-".repeat(90));
                for t in results {
                    let dur = format!("{}:{:02}", t.duration_secs / 60, t.duration_secs % 60);
                    let clip = |s: &str, n: usize| -> String {
                        if s.chars().count() > n {
                            format!("{}...", s.chars().take(n - 3).collect::<String>())
                        } else {
                            s.to_string()
                        }
                    };
                    let (title, artist) = (clip(&t.title, 30), clip(&t.artist, 22));
                    println!(
                        "{:<12} {:<32} {:<24} {:<10} {:<6}",
                        t.id, title, artist, t.audio_quality, dur
                    );
                }
            }
        }
        "--play" => {
            if args.len() < 3 {
                eprintln!("Usage: TIDE --play <track_id>");
                return Ok(());
            }
            let track_id = &args[2];
            let mut svc = TidalService::with_device_auth()?;
            if !svc.load_session().await.unwrap_or(false) {
                eprintln!("You are not logged in. Run `TIDE --login` first.");
                return Ok(());
            }

            println!("Resolving track '{}'...", track_id);
            let api = svc.handle().ok_or("no credentials")?;
            let track = api.track(track_id).await?;
            println!(
                "Found: '{}' by '{}' (Album: '{}')",
                track.title, track.artist, track.album
            );
            println!(
                "Duration: {}:{:02}",
                track.duration_secs / 60,
                track.duration_secs % 60
            );

            // Without the key the saved file could never be read again.
            vault_key::install()?;
            let cache = AudioCache::new()?;
            let audio_file = if let Some(local_path) = cache.get_cached(&track.id, QUALITY_KEY) {
                println!(
                    " Audio Cache HIT: Playing directly from local SSD (0ms network, no phone home)"
                );
                local_path
            } else {
                println!(
                    " Audio Cache MISS: Fetching MAX Hi-Res stream and caching to local SSD..."
                );
                let stream_info = api.stream(&track.id, "max").await?;
                println!(
                    "Stream quality: {} ({}-bit / {} Hz, {} segment(s))",
                    stream_info.quality,
                    stream_info.bit_depth,
                    stream_info.sample_rate,
                    stream_info.urls.len()
                );
                let path = cache
                    .fetch_or_cache(&track.id, QUALITY_KEY, &stream_info.urls)
                    .await?;
                cache.enforce_quota()?;
                println!(" Cached to {}", path.display());
                path
            };

            let player = AudioPlayer::new()?;
            let queue_item = TrackQueueItem {
                id: track.id.clone(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                file_path: audio_file,
                duration: Duration::from_secs(track.duration_secs as u64),
                loudness: None,
            };

            println!(
                "\n▶ Now Playing: '{}' - '{}' [MAX Hi-Res]",
                track.title, track.artist
            );
            println!("Press Ctrl+C to stop playback.\n");

            player.play_track(queue_item)?;
            if let Some(f) = player.format_info() {
                println!(
                    "Decoding {}-bit / {} Hz -> device at {} Hz",
                    f.bits_per_sample,
                    f.sample_rate,
                    player.sample_rate()
                );
            }

            let total_secs = track.duration_secs as u64;
            loop {
                let elapsed = player.elapsed();
                let secs = elapsed.as_secs();
                let pct = (secs as f64 / total_secs.max(1) as f64 * 100.0).min(100.0);
                print!(
                    "\r[Playing] {:02}:{:02} / {:02}:{:02} ({:.1}%)",
                    secs / 60,
                    secs % 60,
                    total_secs / 60,
                    total_secs % 60,
                    pct
                );
                use std::io::Write;
                let _ = std::io::stdout().flush();

                if secs >= total_secs || player.is_finished() {
                    println!("\nPlayback completed!");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        unknown => {
            eprintln!(
                "Unknown argument '{}'. Run `TIDE --help` for usage.",
                unknown
            );
        }
    }
    Ok(())
}
