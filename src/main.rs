fn main() {
    if let Err(error) = futter::run() {
        eprintln!("Error: {}", error);
        std::process::exit(1);
    }
}
