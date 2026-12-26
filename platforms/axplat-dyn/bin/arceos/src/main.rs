//! The platform owns the executable and chooses one application at link time.

mod application;

axplat_dyn::entry!(arceos::start_std, arceos::start_secondary);

fn main() {
    application::run();
}
