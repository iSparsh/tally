#[path = "../own_home/mod.rs"]
mod own_home;
#[cfg(target_arch = "x86_64")]
mod scenario;
#[cfg(target_arch = "x86_64")]
#[path = "../selection/mod.rs"]
mod selection;
#[cfg(target_arch = "x86_64")]
mod sweep;
#[cfg(target_arch = "x86_64")]
mod tracer;

fn main() {
    #[cfg(target_arch = "x86_64")]
    sweep::main();
}
