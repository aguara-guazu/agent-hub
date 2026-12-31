use super::*;

#[test]
fn reads_split_lines_and_skips_invalid_ones() {
    let mut buffer = ReadBuffer::default();
    buffer.append(b"no json\r\n{\"jsonrpc\":\"2.0\",").unwrap();
    assert_eq!(buffer.next_message(), Some(Err(InvalidMessage::Json)));
    assert_eq!(buffer.next_message(), None);
    buffer.append(b"\"method\":\"ping\",\"id\":1}\r\n").unwrap();
    assert!(matches!(
        buffer.next_message(),
        Some(Ok(Message::Request { .. }))
    ));
    assert_eq!(buffer.next_message(), None);
}

#[test]
fn refuses_to_grow_past_the_limit() {
    let mut buffer = ReadBuffer::default();
    buffer.append(&vec![b'a'; MAX_BUFFER_BYTES]).unwrap();
    assert_eq!(buffer.append(b"a"), Err(BufferOverflow));
}

#[test]
fn reads_the_same_however_the_lines_arrive() {
    let text = "{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\r\n\nno json\n\
                {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\"";
    let read = |size: usize, at_once: usize| {
        let (mut buffer, mut found) = (ReadBuffer::default(), Vec::new());
        for chunk in text.as_bytes().chunks(size) {
            buffer.append(chunk).unwrap();
            found.extend((0..at_once).map_while(|_| buffer.next_message()));
        }
        found.extend(std::iter::from_fn(|| buffer.next_message()));
        found
    };
    let whole = read(text.len(), usize::MAX);
    assert_eq!(whole.len(), 4);
    for size in 1..text.len() {
        for at_once in [0, 1, usize::MAX] {
            assert_eq!(read(size, at_once), whole, "pieces of {size}");
        }
    }
}
