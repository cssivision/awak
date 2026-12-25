use std::fs::File;
use std::future::{Future, poll_fn};
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::pin::pin;
use std::time::Duration;

use awak::io::Async;
use awak::{block_on, time::timeout};
use futures_util::{AsyncReadExt, AsyncWriteExt};

const LIMIT: Duration = Duration::from_secs(5);

fn blocking_pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let reader = unsafe { File::from_raw_fd(fds[0]) };
    let writer = unsafe { File::from_raw_fd(fds[1]) };
    Ok((reader, writer))
}

#[test]
fn async_new_sets_nonblocking_and_exposes_raw_fd() {
    let (reader, _writer) = blocking_pipe().unwrap();
    let raw_fd = reader.as_raw_fd();

    let flags_before = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    assert_ne!(flags_before, -1);
    assert_eq!(flags_before & libc::O_NONBLOCK, 0);

    let async_reader = Async::new(reader).unwrap();
    assert_eq!(async_reader.as_raw_fd(), raw_fd);

    let flags_after = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    assert_ne!(flags_after, -1);
    assert_ne!(flags_after & libc::O_NONBLOCK, 0);

    let mut probe = [0u8; 4];
    let err = async_reader.get_ref().read(&mut probe).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn async_pipe_read_wakes_on_write_and_deregisters_cleanly() {
    let (reader, writer) = blocking_pipe().unwrap();
    let mut async_reader = Async::new(reader).unwrap();
    let mut async_writer = Async::new(writer).unwrap();

    block_on(timeout(LIMIT, async {
        let mut buf = [0u8; 16];
        let n = {
            let mut read_fut = pin!(async_reader.read(&mut buf));
            let mut wrote = false;
            poll_fn(|cx| {
                let res = read_fut.as_mut().poll(cx);
                if !wrote {
                    assert!(res.is_pending());
                    let written = async_writer.get_ref().write(b"hello awak").unwrap();
                    assert_eq!(written, 10);
                    wrote = true;
                }
                res
            })
            .await
            .unwrap()
        };
        assert_eq!(&buf[..n], b"hello awak");

        async_writer.write_all(b"second").await.unwrap();
        let n2 = async_reader
            .read_with_mut(|f| f.read(&mut buf))
            .await
            .unwrap();
        assert_eq!(&buf[..n2], b"second");
    }))
    .expect("async pipe read/write timed out");

    let inner = async_reader.into_inner().unwrap();
    drop(inner);
    drop(async_writer);
}
