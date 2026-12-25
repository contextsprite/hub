#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // With a command, this is the box's console: it asks the box that runs.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        std::process::exit(sprited::console::command(&args));
    }
    sprited::run(sprited::Config::from_env()?).await
}
