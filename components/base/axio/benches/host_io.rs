#![feature(core_io_borrowed_buf, test)]

extern crate test;

use std::{io::BorrowedBuf, mem::MaybeUninit};

use ax_io::{BufReader, BufWriter, Cursor, empty, prelude::*, sink};

#[bench]
fn bench_buffered_reader(b: &mut test::Bencher) {
    b.iter(|| BufReader::new(empty()));
}

#[bench]
fn bench_buffered_reader_small_reads(b: &mut test::Bencher) {
    let data = (0..u8::MAX).cycle().take(1024 * 4).collect::<Vec<_>>();
    b.iter(|| {
        let mut reader = BufReader::new(&data[..]);
        let mut buf = [0u8; 4];
        for _ in 0..1024 {
            reader.read_exact(&mut buf).unwrap();
            core::hint::black_box(&buf);
        }
    });
}

#[bench]
fn bench_buffered_writer(b: &mut test::Bencher) {
    b.iter(|| BufWriter::new(sink()));
}

#[bench]
fn bench_cursor_write_vec(b: &mut test::Bencher) {
    let slice = &[1; 128];

    b.iter(|| {
        let mut buf = b"some random data to overwrite".to_vec();
        let mut cursor = Cursor::new(&mut buf);

        cursor.write_all(slice).unwrap();
        test::black_box(&cursor);
    })
}

#[bench]
fn bench_read_slice(b: &mut test::Bencher) {
    let buf = [5; 1024];
    let mut dst = [0; 128];

    b.iter(|| {
        let mut rd = &buf[..];
        for _ in 0..8 {
            rd.read_exact(&mut dst).unwrap();
            test::black_box(&dst);
        }
    })
}

#[bench]
fn bench_write_slice(b: &mut test::Bencher) {
    let mut buf = [0; 1024];
    let src = [5; 128];

    b.iter(|| {
        let mut wr = &mut buf[..];
        for _ in 0..8 {
            wr.write_all(&src).unwrap();
            test::black_box(&wr);
        }
    })
}

#[bench]
fn bench_read_vec(b: &mut test::Bencher) {
    let buf = vec![5; 1024];
    let mut dst = [0; 128];

    b.iter(|| {
        let mut rd = &buf[..];
        for _ in 0..8 {
            rd.read_exact(&mut dst).unwrap();
            test::black_box(&dst);
        }
    })
}

#[bench]
fn bench_write_vec(b: &mut test::Bencher) {
    let mut buf = Vec::with_capacity(1024);
    let src = [5; 128];

    b.iter(|| {
        buf.clear();
        let wr = &mut buf;
        for _ in 0..8 {
            wr.write_all(&src).unwrap();
            test::black_box(&wr);
        }
    })
}

#[bench]
#[cfg_attr(miri, ignore)] // Miri isn't fast...
fn bench_read_to_end(b: &mut test::Bencher) {
    b.iter(|| {
        let mut lr = ax_io::repeat(1).take(10000000);
        let mut vec = Vec::with_capacity(1024);
        ax_io::default_read_to_end(&mut lr, &mut vec, None).unwrap()
    });
}

#[bench]
fn bench_take_read(b: &mut test::Bencher) {
    b.iter(|| {
        let mut buf = [0; 64];

        [255; 128].take(64).read(&mut buf).unwrap();
        test::black_box(buf);
    });
}

#[bench]
fn bench_take_read_buf(b: &mut test::Bencher) {
    b.iter(|| {
        let buf: &mut [_] = &mut [MaybeUninit::uninit(); 64];

        let mut buf: BorrowedBuf<'_, u8> = buf.into();

        [255; 128].take(64).read_buf(buf.unfilled()).unwrap();
        test::black_box(buf.filled());
    });
}
