use std::sync::OnceLock;

use tokio::runtime::{Handle, LocalRuntime};

static TASK_HANDLER: OnceLock<Handle> = OnceLock::new();

pub fn get_backend_runtime_handle() -> &'static Handle {
    TASK_HANDLER
        .get()
        .expect("backend runtime handle not initialized")
}

pub fn init_backend_runtime_handle() {
    let (created, is_created) = tokio::sync::oneshot::channel();

    std::thread::spawn(|| {
        let rt = LocalRuntime::new().unwrap();
        let _ = TASK_HANDLER.set(rt.handle().clone());

        created.send(()).unwrap();
        rt.block_on(std::future::pending::<()>());
    });

    is_created.blocking_recv().unwrap();
}
