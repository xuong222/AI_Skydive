fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Local diagnostic: the X11 window list, printed here only. Nothing is sent.
    if args.first().is_some_and(|arg| arg == "windows") {
        std::process::exit(freefall_linux::x11::print_windows());
    }
    std::process::exit(freefall_client_core::runner::main(freefall_linux::CLIENT_NAME, freefall_linux::real_backends));
}
