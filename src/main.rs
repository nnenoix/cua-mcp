fn main() {
    std::process::exit(cua_mcp::cli::run(std::env::args().skip(1).collect()));
}
