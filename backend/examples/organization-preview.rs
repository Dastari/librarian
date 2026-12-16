//! Local operator tool. See the organisation preview instructions in README.md.
use anyhow::Result;
use librarian::services::library_scan::preview;
use std::path::Path;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let mut args = std::env::args().skip(1).peekable();
    let json = args.next_if(|a| a == "--json").is_some();
    let names = args.collect::<Vec<_>>();
    let db = std::env::var("DATABASE_PATH").unwrap_or_else(|_| "./data/librarian.db".into());
    let reports = preview::report(Path::new(&db), &names).await?;
    let data = serde_json::to_string(&reports)?;
    if json {
        println!("{data}");
    } else {
        // Filenames can contain arbitrary markup, including a closing script tag.
        let html = include_str!("organization-preview.html")
            .replace(
                "{{time}}",
                &chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string(),
            )
            .replace("{{reports}}", &data.replace('<', "\\u003c"));
        println!("{html}");
    }
    Ok(())
}
