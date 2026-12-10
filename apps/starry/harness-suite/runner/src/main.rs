fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("harness-suite: StarryOS harness test runner");
        println!("usage: harness-suite <run|list|selftest> [options]");
        println!("(scaffold: subcommands are not implemented yet)");
        return;
    }
    eprintln!(
        "harness-suite: unknown command `{}` (not implemented yet)",
        args[0]
    );
    std::process::exit(2);
}
