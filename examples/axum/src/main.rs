// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! bookshelf: `cargo run` (the settings from the environment, lib.rs).

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let settings = nucleus_example_axum::Settings::from_env()?;
    let app = nucleus_example_axum::application(&settings).await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", settings.port)).await?;
    println!("bookshelf on http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
