use ax_sync::mutex::Mutex;

fn main() {
    let lock = Mutex::new_initialized(1usize);
    drop(lock.lock());
}
