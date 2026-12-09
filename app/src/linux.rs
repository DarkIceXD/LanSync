use anyhow::Result;
use clap::Parser;
use nsh_platform_linux::{AppOptions, AppSource, gtk4::glib, run_app};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "LANSync desktop")]
struct Args {
    /// Private engine profile (defaults to the CLI's profile).
    #[arg(long)]
    state: Option<PathBuf>,
}

fn main() -> Result<glib::ExitCode> {
    let session = lansync_ui::desktop_session(Args::parse().state)?;
    let code = run_app(
        AppSource::Rust(lansync_ui::root()),
        AppOptions {
            title: "LANSync".into(),
            app_id: "net.lansync.app".into(),
            ..Default::default()
        },
    );
    session.close()?;
    Ok(code)
}
