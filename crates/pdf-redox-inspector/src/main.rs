mod backlinks;
mod camera;
mod config_editor;
mod content_view;
mod hidden_review;
mod overlay_bounds;
mod report_view;
mod session_io;
mod source_paints;
mod spatial_paints;
mod state;
mod tiles;
mod ui;
mod worker;

use state::State;
use std::path::PathBuf;
use worker::Side;
use yarugc_app::{EventLoop, NativeApp, WindowOptions, dpi::LogicalSize};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "--benchmark") {
        args.next();
        return worker::benchmark(args).map_err(Into::into);
    }
    if args.peek().is_some_and(|arg| arg == "--benchmark-pair") {
        args.next();
        return worker::benchmark_pair(args).map_err(Into::into);
    }
    if args.peek().is_some_and(|arg| arg == "--benchmark-source") {
        args.next();
        return worker::benchmark_source(args).map_err(Into::into);
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
    let (tx, replies) = tokio::sync::mpsc::unbounded_channel();
    let _worker = std::thread::Builder::new()
        .name("pdf-inspector".to_owned())
        .spawn(move || worker::run(rx, &tx))?;
    let mut state = State::new(runtime.handle().clone(), requests, replies);
    if let Some(path) = args.next() {
        state.initial_after = args.next().map(PathBuf::from);
        state.open(Side::Before, PathBuf::from(path));
    }
    let app = NativeApp::new_simple(
        state,
        ui::view,
        WindowOptions::new("PDF Redox · Inspector")
            .with_initial_inner_size(LogicalSize::new(1500.0, 900.0))
            .with_min_inner_size(LogicalSize::new(900.0, 550.0)),
    );
    app.run_in(EventLoop::with_user_event())?;
    Ok(())
}
