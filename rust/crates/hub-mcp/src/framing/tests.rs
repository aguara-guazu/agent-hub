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
