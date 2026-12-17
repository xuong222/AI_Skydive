fn main() {
    // GNU ld drops the runtime's kernel32 heap imports when this crate also
    // imports kernel32.dll through raw-dylib. Without these, the process
    // crashes on its first allocation and a double-clicked window just closes.
    println!("cargo:rustc-link-arg-bins=-Wl,-u,GetProcessHeap");
    println!("cargo:rustc-link-arg-bins=-Wl,-u,HeapAlloc");
    println!("cargo:rustc-link-arg-bins=-Wl,-u,HeapFree");
}
