use std::future::{poll_fn, Future};
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net;
use std::pin::pin;
use std::time::Duration;

use awak::net::UnixStream;
use awak::{block_on, time::timeout};
use futures_util::AsyncReadExt;

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn peek_empty_buffer_does_not_wait() {
    let (reader, _writer) = net::UnixStream::pair().unwrap();
    let reader = UnixStream::from_std(reader).unwrap();

    let n = block_on(timeout(LIMIT, reader.peek(&mut [])))
        .expect("peek with an empty buffer stalled")
        .unwrap();
    assert_eq!(n, 0);
}

#[test]
fn peek_wakes_when_data_arrives() {
    let (reader, mut writer) = net::UnixStream::pair().unwrap();
    let reader = UnixStream::from_std(reader).unwrap();

    block_on(timeout(LIMIT, async {
        let mut buf = [0; 8];
        let n = {
            let mut peek = pin!(reader.peek(&mut buf));
            let mut sent = false;
            poll_fn(|cx| {
                let result = peek.as_mut().poll(cx);
                if !sent {
                    assert!(result.is_pending());
                    writer.write_all(b"a").unwrap();
                    sent = true;
                }
                // Yield the original Pending so the reactor can wake the peek.
                result
            })
            .await
            .unwrap()
        };
        assert_eq!(n, 1);
        assert_eq!(&buf[..n], b"a");
    }))
    .expect("peek did not wake when data arrived");
}

#[test]
fn peek_preserves_buffered_data_through_peer_shutdown() {
    let (reader, mut writer) = net::UnixStream::pair().unwrap();
    let mut reader = UnixStream::from_std(reader).unwrap();
    writer.write_all(b"abc").unwrap();
    writer.shutdown(Shutdown::Write).unwrap();

    block_on(timeout(LIMIT, async {
        for _ in 0..2 {
            let mut first = [0];
            assert_eq!(reader.peek(&mut first).await.unwrap(), 1);
            assert_eq!(&first, b"a");
        }

        let mut data = [0; 3];
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
        assert_eq!(reader.peek(&mut [0]).await.unwrap(), 0);
    }))
    .expect("peek or read stalled after peer shutdown");
}
