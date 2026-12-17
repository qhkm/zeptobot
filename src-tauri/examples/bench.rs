//! Model benchmark. See `src/bench.rs`; `--help` lists the options.

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = zeptobot_lib::bench::run_cli(args).await {
        eprintln!("{e}");
        std::process::exit(2);
    }
}
