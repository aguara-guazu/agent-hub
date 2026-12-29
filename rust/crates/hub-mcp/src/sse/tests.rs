use super::*;

#[test]
fn parses_events_split_anywhere() {
    let stream = "\u{feff}retry: 250\r\n: comment\r\nid: 7\ndata: a\ndata:b\revent: message\n\n\ndata\n\nid: x\n\n";
    for size in [1, 3, stream.len()] {
        let mut parser = Parser::default();
        let mut events = Vec::new();
        for chunk in stream.as_bytes().chunks(size) {
            parser.feed(chunk, &mut events).unwrap();
        }
        assert_eq!(parser.retry, Some(250));
        assert_eq!(
            events,
            [
                Event {
                    id: Some("7".to_owned()),
                    event: Some("message".to_owned()),
                    data: "a\nb".to_owned(),
                },
                Event::default(),
            ]
        );
    }
}

#[test]
fn refuses_an_endless_line() {
    let mut parser = Parser::default();
    let chunk = vec![b'a'; MAX_EVENT_BYTES + 1];
    assert_eq!(parser.feed(&chunk, &mut Vec::new()), Err(EventTooLarge));
}
