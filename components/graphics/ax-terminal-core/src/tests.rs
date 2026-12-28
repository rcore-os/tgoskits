use super::*;

#[test]
fn split_sequences_wrap_scroll_and_restore() {
    let mut t = Terminal::new(4, 2).unwrap();
    for byte in "abc界\r\n\x1b[31mX\x1b[?1049hOTHER\x1b[?1049l".as_bytes() {
        t.write(&[*byte]);
    }
    assert_eq!(t.row(0)[0].ch, '界');
    assert_eq!(t.row(0)[1].ch, '\0');
    assert_eq!(
        t.row(1)[0],
        Cell {
            ch: 'X',
            fg: COLORS[1],
            ..BLANK
        }
    );
    assert_eq!(t.cursor(), Some((1, 1)));
    t.write(b"\x1b[65535;65535H\x1b[2J");
    assert_eq!(t.cursor(), Some((3, 1)));
    assert!(t.row(1).iter().all(|c| c.ch == ' '));
}

#[test]
fn key_release_repeat_and_focus() {
    let mut k = Keyboard::default();
    k.event(29, 1);
    assert_eq!(k.event(46, 1), Some(Key::Byte(3)));
    k.event(56, 1);
    assert_eq!(k.event(60, 1), Some(Key::Switch(2)));
    k.event(29, 0);
    k.event(56, 0);
    assert_eq!(k.event(46, 2), Some(Key::Byte(b'c')));
}
