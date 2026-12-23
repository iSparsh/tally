#[cfg(target_arch = "x86_64")]
mod scenario;
#[cfg(target_arch = "x86_64")]
mod sweep;
#[cfg(target_arch = "x86_64")]
mod tracer;

fn main() {
    #[cfg(target_arch = "x86_64")]
    sweep::main();
}
