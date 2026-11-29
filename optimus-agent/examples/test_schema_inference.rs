use optimus_agent::schema::discover_schema_llm;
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
    let provider = create_provider(&config.llm);

    if let Some(llm) = provider {
        println!("Testing schema inference with LLM: {}", llm.model_name());
        println!();

        let sample_grid = r#"
MARKET TYPE     QUOTE TYPE
DEAL TYPE      DEAL ID       
ORDER NUMBER   SETTLEMENT NO  
BUYER          SELLER        
ISIN           ISSUER NAME
MATURITY DATE  QUANTITY      
DEAL DATE      PRICE        
TRADE VALUE    ACCRUED
"#;

        match discover_schema_llm(sample_grid, Some(llm.as_ref()), None, None, None).await {
            Ok((schema, usage)) => {
                println!("=== SUCCESS ===");
                println!("Schema: {}", schema);
                println!(
                    "\nToken usage: {} in, {} out",
                    usage.input_tokens, usage.output_tokens
                );
            }
            Err(e) => {
                eprintln!("Schema inference failed: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        eprintln!("No LLM provider available");
        std::process::exit(1);
    }

    Ok(())
}
