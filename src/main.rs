mod capture;
mod compositor;
mod platform;
mod render;
mod scene;
mod ui;
mod xwayland;

use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut compositor = compositor::Compositor::new()?;
    compositor.run()?;

    tracing::info!("noir shut down cleanly");
    Ok(())
}
