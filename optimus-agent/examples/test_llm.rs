use optimus_agent::{create_provider, OptimusConfig};

/// Minimal `.env` loader: reads `./.env` if present, ignores errors, skips
/// blanks/comments, strips surrounding quotes, and never overwrites a variable
/// that is already set in the environment.
fn load_dotenv() {
    let Ok(contents) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        std::env::set_var(key, value);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    load_dotenv();

    let config = OptimusConfig::from_env();
    println!("API Key set: {}", config.llm.api_key.is_some());
    println!("Base URL: {}", config.llm.base_url);
    println!("Model: {}", config.llm.model);
    println!("Provider enabled: {}", config.llm.provider_enabled);

    if let Some(provider) = create_provider(&config.llm) {
        println!("\nProvider created: {}", provider.model_name());

        let system = "You are a helpful assistant.";
        let user = "Say 'Hello, LLM!' in exactly those words.";

        println!("\nSending request...");
        match provider.complete(system, user).await {
            Ok((response, usage)) => {
                println!("\n=== SUCCESS ===");
                println!("Response: {}", response);
                println!("\nUsage:");
                println!("  Input tokens: {}", usage.input_tokens);
                println!("  Output tokens: {}", usage.output_tokens);
                println!("  Estimated cost: {} cents", usage.estimated_cost_cents);
            }
            Err(e) => {
                eprintln!("\n=== FAILED ===");
                eprintln!("LLM call failed: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        eprintln!("No provider created - API key not set or invalid config");
        std::process::exit(1);
    }

    Ok(())
}
