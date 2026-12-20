//! The `usbkvm` binary; see ARCHITECTURE.md.

#[global_allocator]
static ALLOCATOR: usbkvm::logger::CountingAllocator = usbkvm::logger::CountingAllocator;

fn main() -> std::process::ExitCode {
    usbkvm::main()
}
