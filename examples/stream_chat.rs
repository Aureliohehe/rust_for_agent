use tokio::task::JoinSet;
use tracing::{Instrument, Level};
use tracing_subscriber::FmtSubscriber;

use agentloom::{
    constant::LIQUID_LFM_2,
    llm::{semaphore::get_semaphore, stream::chat_stream_with_retry},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv()?;
    // let url=std::env::var("OPENAI_BASE_URL")?;
    // println!("{url}");

    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;
    let prompts = vec![
        "what is the ownership in rust",
        "what is async program",
        "how to use async mechanism in rust",
        "explain the closure in rust",
        "the biggest difference with Arc and Rc in rust",
        "what is the trait in rust",
    ];

    let mut set = JoinSet::new();
    for prompt in prompts {
        let span = tracing::info_span!("Chat", prompt = prompt);
        set.spawn(
            async move {
                tracing::info!("\n{prompt}");
                let permit = get_semaphore().acquire().await?;
                let output = chat_stream_with_retry(
                    LIQUID_LFM_2,
                    Some("you are a helpful assistant"),
                    prompt,
                )
                .await?;
                drop(permit);
                Ok::<_, anyhow::Error>((prompt, output))
            }
            .instrument(span),
        );
    }

    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok((prompt, result))) => tracing::info!("\n{prompt}\n{result}"),
            Ok(Err(err)) => tracing::error!("Task panic:{err}"),
            Err(err) => tracing::error!("Task panic:{err}"),
        }
    }

    Ok(())
}
