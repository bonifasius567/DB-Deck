//! Bridge between the GTK main loop and a background tokio runtime.
//!
//! All database and podman I/O runs on tokio; results come back to the
//! GTK thread through [`spawn`], so the UI never blocks.

use std::future::Future;
use std::sync::OnceLock;

use gtk::glib;

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("dbdeck-io")
            .build()
            .expect("tokio runtime")
    })
}

/// Run `fut` on tokio, then call `done` with its output on the GTK thread.
pub fn spawn<F, T>(fut: F, done: impl FnOnce(T) + 'static)
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = runtime().spawn(fut);
    glib::spawn_future_local(async move {
        match handle.await {
            Ok(value) => done(value),
            Err(e) => eprintln!("dbdeck: background task failed: {e}"),
        }
    });
}

/// Await a tokio future from GTK-side async code.
pub async fn run<F, T>(fut: F) -> anyhow::Result<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    Ok(runtime().spawn(fut).await?)
}
