fn main() {
    // Before any window. Disclosure uses MessageBox, and the shell creates
    // HWNDs; DPI awareness cannot be changed after that. Capture, UI
    // Automation, window rects and the pointer then share physical pixels.
    freefall_windows::wnd::dpi_aware();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Local diagnostics: they print to this terminal only and send nothing.
    match args.first().map(String::as_str) {
        None => std::process::exit(freefall_windows::shell::main(&[])),
        Some("windows") => std::process::exit(freefall_windows::diag::windows()),
        Some("elements") => std::process::exit(freefall_windows::diag::elements(&args[1..])),
        Some("snap") => std::process::exit(freefall_windows::diag::snap(&args[1..])),
        Some("act") => std::process::exit(freefall_windows::diag::act(&args[1..])),
        Some("app") => std::process::exit(freefall_windows::shell::main(&args[1..])),
        _ => {}
    }
    std::process::exit(freefall_client_core::runner::main(
        freefall_windows::CLIENT_NAME,
        freefall_windows::real_backends,
    ));
}
