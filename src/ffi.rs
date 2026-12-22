use crate::{Error, S3Space};
use errno::{set_errno, Errno};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::{mpsc, LazyLock, Mutex};
use std::thread;
use tokio::runtime::Builder;

struct Connection {
    close: mpsc::Sender<()>,
    worker: thread::JoinHandle<Result<(), Error>>,
}

static CONNECTIONS: LazyLock<Mutex<HashMap<usize, Connection>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn report(result: thread::Result<Result<(), Error>>) {
    set_errno(Errno(match result {
        Ok(Ok(())) => 0,
        Ok(Err(Error::Conflict)) => libc::EAGAIN,
        Ok(Err(Error::Address | Error::InvalidNode | Error::ObjectKey)) => libc::EINVAL,
        _ => libc::EIO,
    }));
}

#[no_mangle]
unsafe extern "C" fn kvspaceConnect(address: *const c_char) -> *mut c_void {
    set_errno(Errno(libc::EINVAL));
    if address.is_null() {
        return ptr::null_mut();
    }
    let Ok(address) = CStr::from_ptr(address).to_str() else {
        return ptr::null_mut();
    };
    let address = address.to_owned();
    let (ready, handle) = mpsc::sync_channel(0);
    let (close, finish) = mpsc::channel();
    let worker = thread::Builder::new().spawn(move || {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let mut space = runtime.block_on(S3Space::open(&address))?;
        ready.send(space.memory().handle() as usize).unwrap();
        finish.recv().unwrap();
        runtime.block_on(space.commit())
    });
    let Ok(worker) = worker else {
        set_errno(Errno(libc::EAGAIN));
        return ptr::null_mut();
    };
    let Ok(handle) = handle.recv() else {
        report(worker.join());
        return ptr::null_mut();
    };
    CONNECTIONS
        .lock()
        .unwrap()
        .insert(handle, Connection { close, worker });
    set_errno(Errno(0));
    handle as *mut c_void
}

#[no_mangle]
extern "C" fn kvspaceClose(handle: *mut c_void) {
    let Some(connection) = CONNECTIONS.lock().unwrap().remove(&(handle as usize)) else {
        set_errno(Errno(libc::EINVAL));
        return;
    };
    connection.close.send(()).unwrap();
    report(connection.worker.join());
}
