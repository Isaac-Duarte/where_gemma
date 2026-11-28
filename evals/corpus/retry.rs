pub fn retry<T, E>(mut f: impl FnMut() -> Result<T, E>, attempts: u32) -> Result<T, E> {
    let mut delay = std::time::Duration::from_millis(100);
    for _ in 1..attempts {
        if let Ok(v) = f() { return Ok(v); }
        std::thread::sleep(delay);
        delay *= 2;
    }
    f()
}
