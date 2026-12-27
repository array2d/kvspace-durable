use crate::kvspace::*;
use crate::{Error, S3Space, KVSPACE_TEXT_STRICT};
use errno::{set_errno, Errno};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::mpsc;
use std::thread;
use tokio::runtime::{Builder, Runtime};

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Anchor {
    node_offset: u64,
    epoch: u64,
    depth: u64,
    flags: u32,
}

struct Session {
    space: S3Space,
    runtime: Runtime,
    anchors: HashMap<Anchor, String>,
}

type Operation = Box<dyn FnOnce(&mut Session) + Send>;
struct Connection {
    base: usize,
    requests: mpsc::Sender<Operation>,
    worker: thread::JoinHandle<crate::Result<()>>,
}

fn status(error: Error) -> i32 {
    match error {
        Error::Storage(code) => code,
        Error::Conflict => -libc::EAGAIN,
        Error::Address | Error::InvalidNode | Error::ObjectKey => -libc::EINVAL,
        _ => -libc::EIO,
    }
}

#[no_mangle]
unsafe extern "C" fn kvspaceConnect(address: *const c_char) -> *mut Connection {
    set_errno(Errno(libc::EINVAL));
    if address.is_null() {
        return ptr::null_mut();
    }
    let Ok(address) = CStr::from_ptr(address).to_str() else {
        return ptr::null_mut();
    };
    let address = address.to_owned();
    let (ready, opened) = mpsc::sync_channel(0);
    let (requests, commands) = mpsc::channel::<Operation>();
    let worker = thread::Builder::new().spawn(move || {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let space = runtime.block_on(S3Space::open(&address))?;
        let mut session = Session {
            space,
            runtime,
            anchors: HashMap::new(),
        };
        ready
            .send(crate::kvspaceXvalueInProcessAddress(session.space.memory.handle()) as usize)
            .unwrap();
        for operation in commands {
            operation(&mut session);
        }
        session.runtime.block_on(session.space.commit())
    });
    let Ok(worker) = worker else {
        set_errno(Errno(libc::EAGAIN));
        return ptr::null_mut();
    };
    let Ok(base) = opened.recv() else {
        report(worker);
        return ptr::null_mut();
    };
    set_errno(Errno(0));
    Box::into_raw(Box::new(Connection {
        base,
        requests,
        worker,
    }))
}

fn report(worker: thread::JoinHandle<crate::Result<()>>) {
    let code = match worker.join() {
        Ok(Ok(())) => 0,
        Ok(Err(error)) => -status(error),
        Err(_) => libc::EIO,
    };
    set_errno(Errno(code));
}

#[no_mangle]
unsafe extern "C" fn kvspaceClose(handle: *mut Connection) {
    if handle.is_null() {
        set_errno(Errno(libc::EINVAL));
        return;
    }
    let Connection {
        requests, worker, ..
    } = *Box::from_raw(handle);
    drop(requests);
    report(worker);
}

unsafe fn run(
    handle: *mut Connection,
    operation: impl FnOnce(&mut Session) -> crate::Result<i32> + Send + 'static,
) -> i32 {
    let Some(connection) = handle.as_ref() else {
        return -libc::EINVAL;
    };
    let (reply, response) = mpsc::sync_channel(0);
    let request = Box::new(move |session: &mut Session| {
        let _ = reply.send(operation(session).unwrap_or_else(status));
    });
    if connection.requests.send(request).is_err() {
        return -libc::EIO;
    }
    response.recv().unwrap_or(-libc::EIO)
}

extern "C" {
    fn kvspaceMemoryListLength(
        handle: *mut c_void,
        key: *const u8,
        length: u64,
        anchor: *const Anchor,
        format: i32,
        count: *mut i64,
        maximum: *mut u64,
    ) -> i32;
    fn kvspaceMemoryList(
        handle: *mut c_void,
        key: *const u8,
        length: u64,
        anchor: *const Anchor,
        format: i32,
        names: *mut u8,
        capacity: u64,
        used: *mut u64,
        count: *mut u64,
        generation: *mut u64,
    ) -> i32;
    fn kvspaceMemoryAnchorOf(
        handle: *mut c_void,
        key: *const u8,
        length: u64,
        anchor: *const Anchor,
        format: i32,
        output: *mut Anchor,
    ) -> i32;
}

struct Key {
    data: usize,
    length: u64,
    anchor: Option<Anchor>,
    format: i32,
}

impl Key {
    unsafe fn new(key: *const u8, length: u64, anchor: *const Anchor, format: i32) -> Self {
        Self {
            data: key as usize,
            length,
            anchor: anchor.as_ref().copied(),
            format,
        }
    }

    unsafe fn path(&self, session: &Session) -> crate::Result<String> {
        let mut path = Vec::new();
        if let Some(anchor) = self.anchor {
            let parent = session
                .anchors
                .get(&anchor)
                .ok_or(Error::Storage(-libc::ESTALE))?;
            let mut current = Anchor::default();
            let code = kvspaceMemoryAnchorOf(
                session.space.memory.handle(),
                parent.as_ptr(),
                parent.len() as u64,
                ptr::null(),
                KVSPACE_TEXT_STRICT,
                &mut current,
            );
            if code != 0 || current != anchor {
                return Err(Error::Storage(-libc::ESTALE));
            }
            path.extend_from_slice(parent.as_bytes());
        }
        let render = |text, capacity, used: &mut u64| {
            kvspaceKeyToText(
                self.data as *const u8,
                self.length,
                self.anchor
                    .as_ref()
                    .map_or(ptr::null(), |anchor| ptr::from_ref(anchor).cast()),
                self.format,
                KVSPACE_TEXT_STRICT,
                text,
                capacity,
                used,
            )
        };
        let mut length = 0;
        let code = render(ptr::null_mut(), 0, &mut length);
        if code != 0 {
            return Err(Error::Storage(code));
        }
        let start = path.len();
        path.resize(start + length as usize + 1, 0);
        let code = render(path.as_mut_ptr().add(start), length + 1, &mut length);
        if code != 0 {
            return Err(Error::Storage(code));
        }
        path.pop();
        String::from_utf8(path).map_err(|_| Error::InvalidNode)
    }
}

#[no_mangle]
unsafe extern "C" fn kvspaceXvalueInProcessAddress(handle: *mut Connection) -> *mut u8 {
    handle
        .as_ref()
        .map_or(ptr::null_mut(), |connection| connection.base as *mut u8)
}

#[no_mangle]
unsafe extern "C" fn kvspaceAnchorOf(
    handle: *mut Connection,
    key: *const u8,
    length: u64,
    anchor: *const Anchor,
    format: i32,
    output: *mut Anchor,
) -> i32 {
    if output.is_null() {
        return -libc::EINVAL;
    }
    let key = Key::new(key, length, anchor, format);
    let output = output as usize;
    run(handle, move |session| {
        let path = key.path(session)?;
        session.runtime.block_on(session.space.load(&path))?;
        let code = kvspaceMemoryAnchorOf(
            session.space.memory.handle(),
            path.as_ptr(),
            path.len() as u64,
            ptr::null(),
            KVSPACE_TEXT_STRICT,
            output as *mut Anchor,
        );
        if code == 0 {
            session.anchors.insert(*(output as *mut Anchor), path);
        }
        Ok(code)
    })
}

macro_rules! forward {
    ($name:ident, $native:ident, $prepare:ident $(, $arg:ident: $kind:ty)*) => {
        #[no_mangle]
        unsafe extern "C" fn $name(
            handle: *mut Connection,
            key: *const u8,
            length: u64,
            anchor: *const Anchor,
            format: i32,
            $($arg: $kind),*
        ) -> i32 {
            let key = Key::new(key, length, anchor, format);
            $(let $arg = $arg as usize;)*
            run(handle, move |session| {
                let path = key.path(session)?;
                let path = session.runtime.block_on(session.space.$prepare(&path))?;
                Ok($native(
                    session.space.memory.handle(),
                    path.as_ptr().cast(),
                    path.len() as u64,
                    ptr::null(),
                    KVSPACE_TEXT_STRICT,
                    $($arg as $kind),*
                ))
            })
        }
    };
}
forward!(kvspaceResolveOffset, kvspaceMemoryResolveOffset, prepare, output: *mut u64);
forward!(kvspaceRealloc, kvspaceMemoryRealloc, prepare,
    body: u64, attributes: u64, output: *mut u64);
forward!(kvspaceMakeIndex, kvspaceMemoryMakeIndex, prepare);
forward!(kvspaceFree, kvspaceMemoryFree, prepare_release);
forward!(kvspaceDeleteTree, kvspaceMemoryDeleteTree, prepare_tree);
forward!(kvspaceListMembers, kvspaceMemoryListMembers, prepare, listing: *mut Listing);
forward!(kvspaceListLength, kvspaceMemoryListLength, prepare, count: *mut i64, maximum: *mut u64);
forward!(kvspaceList, kvspaceMemoryList, prepare,
    names: *mut u8, capacity: u64, used: *mut u64, count: *mut u64, generation: *mut u64);

macro_rules! copy {
    ($name:ident,$method:ident) => {
        #[no_mangle]
        unsafe extern "C" fn $name(
            handle: *mut Connection,
            source: *const u8,
            source_length: u64,
            source_anchor: *const Anchor,
            source_format: i32,
            target: *const u8,
            target_length: u64,
            target_anchor: *const Anchor,
            target_format: i32,
        ) -> i32 {
            let source = Key::new(source, source_length, source_anchor, source_format);
            let target = Key::new(target, target_length, target_anchor, target_format);
            run(handle, move |session| {
                let source = source.path(session)?;
                let target = target.path(session)?;
                session
                    .runtime
                    .block_on(session.space.$method(&source, &target))?;
                Ok(0)
            })
        }
    };
}
copy!(kvspaceCopy, copy);
copy!(kvspaceCopyTree, copy_tree);

#[no_mangle]
unsafe extern "C" fn kvspaceRead(
    handle: *mut Connection,
    key: *const u8,
    length: u64,
    anchor: *const Anchor,
    format: i32,
    destination: *mut u8,
    capacity: u64,
    from: u64,
    offset: u64,
    bytes: u64,
) -> i32 {
    if destination.is_null() || capacity > isize::MAX as u64 {
        return -libc::EINVAL;
    }
    let key = Key::new(key, length, anchor, format);
    let destination = destination as usize;
    run(handle, move |session| {
        let target = crate::span(capacity as usize, offset as usize, bytes as usize)?;
        let path = key.path(session)?;
        let data = session.runtime.block_on(session.space.read_slice(
            &path,
            from as usize,
            bytes as usize,
        ))?;
        ptr::copy_nonoverlapping(
            data.as_ptr(),
            (destination as *mut u8).add(target.start),
            data.len(),
        );
        Ok(0)
    })
}

#[no_mangle]
unsafe extern "C" fn kvspaceWrite(
    handle: *mut Connection,
    key: *const u8,
    length: u64,
    anchor: *const Anchor,
    format: i32,
    source: *const u8,
    capacity: u64,
    from: u64,
    offset: u64,
    bytes: u64,
) -> i32 {
    if source.is_null() || capacity > isize::MAX as u64 {
        return -libc::EINVAL;
    }
    let key = Key::new(key, length, anchor, format);
    let source = source as usize;
    run(handle, move |session| {
        let range = crate::span(capacity as usize, from as usize, bytes as usize)?;
        let path = key.path(session)?;
        let data = std::slice::from_raw_parts((source as *const u8).add(range.start), range.len());
        session.runtime.block_on(session.space.write(
            &path,
            data,
            0,
            offset as usize,
            data.len(),
        ))?;
        Ok(0)
    })
}
