use super::*;

use std::os::unix::io::AsRawFd;

/// A context, or `None` where the kernel has no AIO at all.
///
/// `ENOSYS` is a kernel built without `CONFIG_AIO`, or an emulator that
/// does not forward the syscall — neither says anything about this code.
fn context(depth: usize) -> Option<Context> {
    match Context::new(depth) {
        Ok(ctx) => Some(ctx),
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
            eprintln!("AIO test unavailable: {e}");
            None
        }
        Err(e) => panic!("a context: {e}"),
    }
}

/// The structures are only right if the kernel agrees, and the only way to
/// ask is to make it read one.
#[test]
fn the_kernel_reads_what_this_lays_out() {
    let mut buf = [0u8; 8];
    let Some(ctx) = context(4) else { return };

    let path = std::env::temp_dir().join("cp2cl-aio-test");
    std::fs::write(&path, b"aio reads this").unwrap();
    let file = std::fs::File::open(&path).unwrap();

    ctx.submit(file.as_raw_fd(), &mut buf, 7)
        .expect("a queued read");

    let mut events = [IoEvent::default(); 4];
    let done = ctx.wait(&mut events).expect("a finished read");
    assert_eq!(done, 1);
    assert_eq!(events[0].data, 7);
    assert_eq!(events[0].res, 8);
    assert_eq!(&buf, b"aio read");

    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_rather_than_a_hang() {
    let mut buf = [0u8; 8];
    let Some(ctx) = context(4) else { return };

    let error = ctx.submit(-1, &mut buf, 0).expect_err("a refused submit");
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
}
