//! Debug probe: prints exactly what list_removable_drives sees, step by step.
fn main() {
    println!("admin = {}", gbos_maker_lib::debug::probe_admin());
    for line in gbos_maker_lib::debug::probe_drives() {
        println!("{line}");
    }
}
