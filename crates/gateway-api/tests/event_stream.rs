use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use gateway_api::{Client, EventPoll};

#[test]
fn event_stream_times_out_then_delivers_event_and_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.write_all(b": ping\n\n").unwrap();
        stream.flush().unwrap();
        release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("main test should release event");
        stream
            .write_all(
                b"event: config.reloaded\ndata: {\"type\":\"config.reloaded\",\"config_rev\":2}\n\n",
            )
            .unwrap();
        stream.flush().unwrap();
    });

    let client = Client::new(&format!("http://{addr}"), "token").unwrap();
    let mut events = client
        .events_with_read_timeout(Duration::from_millis(40))
        .unwrap();
    assert!(matches!(events.poll().unwrap(), EventPoll::Timeout));
    release_tx.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let event = loop {
        assert!(Instant::now() < deadline, "timed out waiting for SSE event");
        match events.poll().unwrap() {
            EventPoll::Event(event) => break event,
            EventPoll::Timeout => continue,
            EventPoll::Closed => panic!("stream closed before event"),
        }
    };
    assert_eq!(event.kind, "config.reloaded");
    assert_eq!(event.config_rev, 2);

    let closed = loop {
        assert!(Instant::now() < deadline, "timed out waiting for close");
        match events.poll().unwrap() {
            EventPoll::Timeout => continue,
            other => break matches!(other, EventPoll::Closed),
        }
    };
    assert!(closed);
    handle.join().unwrap();
}
