#[cfg(target_os = "linux")]
#[path = "../linux_mount.rs"]
mod linux_mount;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux_mount::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("agy-mount is only required and supported on Linux");
    std::process::exit(1);
}
