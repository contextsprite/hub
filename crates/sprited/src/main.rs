#[tokio::main]
async fn main() -> anyhow::Result<()> {
    sprited::run(sprited::Config::from_env()?).await
}
