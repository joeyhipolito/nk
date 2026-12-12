//! The `nk` program. All the work is in the library; this only hands over the arguments.

fn main() {
    // `std::env::args()` panics on an argument that is not UTF-8, and `nk brief` must exit 0 for
    // any argument, so the arguments are read as they are and converted with the odd bytes replaced.
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    std::process::exit(nk_cli::run_main(args));
}
