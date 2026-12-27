#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tv_plugin_sdk::run_service(env!("CARGO_PKG_VERSION"), tv_plugin_fntv::router()).await
}
