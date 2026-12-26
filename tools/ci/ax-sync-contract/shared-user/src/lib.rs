use rsext4::sync::mutex::Mutex;

pub fn read_through_shared_binding() -> usize {
    let lock = Mutex::new_initialized(73usize);
    *lock.lock()
}
