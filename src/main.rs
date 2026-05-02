use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use markdown_link_check::{
    CheckOptions, LinkCheckResult, LinkStatus, check_markdown, check_markdown_with_progress,
};
use url::Url;
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(
    name = "markdown-link-check",
    version,
    about = "Checks markdown hyperlinks"
)]
struct Cli {
    #[arg(short = 'p', long = "progress")]
    progress: bool,
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,
    #[arg(short = 'i', long = "ignore", value_delimiter = ',')]
    ignore: Vec<String>,
    #[arg(short = 'a', long = "alive", value_delimiter = ',')]
    alive: Vec<u16>,
    #[arg(short = 'r', long = "retry")]
    retry: bool,
    #[arg(long = "reporters", value_delimiter = ',', default_value = "default")]
    reporters: Vec<String>,
    #[arg(long = "projectBaseUrl")]
    project_base_url: Option<String>,
    #[arg(long = "junit-output")]
    junit_output: Option<PathBuf>,
    #[arg(value_name = "filenamesOrDirectorynamesOrUrls")]
    inputs: Vec<String>,
}

struct Input {
    name: Option<String>,
    markdown: String,
    base_url: Option<String>,
}

struct FileResult {
    name: String,
    err: Option<String>,
    results: Vec<LinkCheckResult>,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(true) => std::process::exit(0),
        Ok(false) => std::process::exit(1),
        Err(err) => {
            eprintln!("\nERROR: {err:#}");
            std::process::exit(1);
        }
    }
}

async fn run(cli: Cli) -> Result<bool> {
    let inputs = load_inputs(&cli).await?;
    let mut ok = true;
    let mut junit_results = Vec::new();

    for input in inputs {
        if !cli.quiet
            && let Some(name) = &input.name
        {
            println!("\nFILE: {name}");
        }

        let mut opts = options_for_input(&cli, input.base_url.clone())?;
        let filename = input.name.unwrap_or_else(|| "stdin".to_owned());
        let check_result = if cli.progress && !cli.quiet {
            check_markdown_with_progress(&input.markdown, opts.clone(), render_progress).await
        } else {
            check_markdown(&input.markdown, opts.clone()).await
        };

        match check_result {
            Ok(results) => {
                if cli.reporters.iter().any(|reporter| reporter == "default") {
                    default_reporter(None, &results, &cli, &filename);
                }
                if results
                    .iter()
                    .any(|result| result.status == LinkStatus::Dead)
                {
                    ok = false;
                }
                if cli.reporters.iter().any(|reporter| reporter == "junit") {
                    junit_results.push(FileResult {
                        name: filename,
                        err: None,
                        results,
                    });
                }
            }
            Err(err) => {
                ok = false;
                let message = err.to_string();
                if cli.reporters.iter().any(|reporter| reporter == "default") {
                    default_reporter(Some(&message), &[], &cli, &filename);
                }
                if cli.reporters.iter().any(|reporter| reporter == "junit") {
                    junit_results.push(FileResult {
                        name: filename,
                        err: Some(message),
                        results: Vec::new(),
                    });
                }
            }
        }

        opts.ignore_patterns.clear();
    }

    if cli.reporters.iter().any(|reporter| reporter == "junit") {
        write_junit(&cli, &junit_results)?;
    }

    Ok(ok)
}

async fn load_inputs(cli: &Cli) -> Result<Vec<Input>> {
    if cli.inputs.is_empty() {
        let mut markdown = String::new();
        io::stdin().read_to_string(&mut markdown)?;
        return Ok(vec![Input {
            name: None,
            markdown,
            base_url: Some(default_file_base_url(&std::env::current_dir()?)?),
        }]);
    }

    let mut inputs = Vec::new();
    for input in &cli.inputs {
        if input.starts_with("http://") || input.starts_with("https://") {
            inputs.push(load_remote_input(input).await?);
            continue;
        }

        let path = PathBuf::from(input);
        if path.is_dir() {
            for entry in WalkDir::new(&path).into_iter().filter_map(Result::ok) {
                if entry.file_type().is_file()
                    && entry.path().extension().is_some_and(|ext| ext == "md")
                {
                    push_file_input(&mut inputs, entry.path(), cli)?;
                }
            }
        } else {
            push_file_input(&mut inputs, &path, cli)?;
        }
    }

    Ok(inputs)
}

async fn load_remote_input(input: &str) -> Result<Input> {
    let body = reqwest::get(input)
        .await?
        .error_for_status()?
        .text()
        .await?;
    let mut parsed = Url::parse(input)?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    let base_url = if let Some(idx) = parsed.path().rfind('/') {
        let base_path = parsed.path()[..=idx].to_owned();
        parsed.set_path(&base_path);
        parsed.to_string()
    } else {
        parsed.to_string()
    };
    Ok(Input {
        name: Some(input.to_owned()),
        markdown: body,
        base_url: Some(base_url),
    })
}

fn push_file_input(inputs: &mut Vec<Input>, path: &Path, cli: &Cli) -> Result<()> {
    let resolved =
        fs::canonicalize(path).with_context(|| format!("File not found: {}", path.display()))?;
    let resolved_string = resolved.to_string_lossy();
    if cli
        .ignore
        .iter()
        .any(|ignore_path| resolved_string.contains(ignore_path))
    {
        return Ok(());
    }
    let markdown = fs::read_to_string(&resolved)
        .with_context(|| format!("Unable to read {}", resolved.display()))?;
    let parent = resolved
        .parent()
        .context("input path has no parent directory")?;
    inputs.push(Input {
        name: Some(path.to_string_lossy().to_string()),
        markdown,
        base_url: Some(default_file_base_url(parent)?),
    });
    Ok(())
}

fn default_file_base_url(path: &Path) -> Result<String> {
    let mut url = Url::from_directory_path(path)
        .map_err(|_| anyhow::anyhow!("invalid file path {}", path.display()))?;
    if !url.as_str().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url.to_string())
}

fn options_for_input(cli: &Cli, base_url: Option<String>) -> Result<CheckOptions> {
    let mut opts = if let Some(config_path) = &cli.config {
        let config = fs::read_to_string(config_path)
            .with_context(|| format!("Config file not accessible: {}", config_path.display()))?;
        serde_json::from_str::<CheckOptions>(&config)
            .with_context(|| format!("Invalid JSON config: {}", config_path.display()))?
    } else {
        CheckOptions::default()
    };

    if opts.base_url.is_none() {
        opts.base_url = base_url;
    }
    if opts.project_base_url.is_none() {
        opts.project_base_url = Some(match &cli.project_base_url {
            Some(path_or_url) if path_or_url.contains("://") => path_or_url.clone(),
            Some(path) => default_file_base_url(Path::new(path))?,
            None => default_file_base_url(&std::env::current_dir()?)?,
        });
    }
    if !cli.alive.is_empty() {
        opts.alive_status_codes = Some(cli.alive.clone());
    }
    if cli.retry {
        opts.retry_on429 = true;
    }

    Ok(opts)
}

fn default_reporter(err: Option<&str>, results: &[LinkCheckResult], cli: &Cli, filename: &str) {
    if let Some(err) = err {
        eprintln!("\n  ERROR: something went wrong!");
        eprintln!("{err}");
    }

    if results.is_empty() && !cli.quiet {
        println!("  No hyperlinks found!");
    }

    for result in results {
        if cli.quiet && result.status != LinkStatus::Dead {
            continue;
        }
        let label = status_label(&result.status);
        if cli.verbose {
            if let Some(err) = &result.err {
                println!(
                    "  [{label}] {} -> Status: {} {err}",
                    result.link, result.status_code
                );
            } else {
                println!(
                    "  [{label}] {} -> Status: {}",
                    result.link, result.status_code
                );
            }
        } else if !cli.quiet {
            println!("  [{label}] {}", result.link);
        }
    }

    if !cli.quiet {
        println!(
            "\n  {} link{} checked.",
            results.len(),
            if results.len() == 1 { "" } else { "s" }
        );
    }

    let dead_links: Vec<&LinkCheckResult> = results
        .iter()
        .filter(|result| result.status == LinkStatus::Dead)
        .collect();
    if !dead_links.is_empty() {
        if cli.quiet {
            eprintln!(
                "\n  ERROR: {} dead link{} found in {} !",
                dead_links.len(),
                if dead_links.len() == 1 { "" } else { "s" },
                filename
            );
        } else {
            eprintln!(
                "\n  ERROR: {} dead link{} found!",
                dead_links.len(),
                if dead_links.len() == 1 { "" } else { "s" }
            );
        }
        for result in dead_links {
            println!(
                "  [{}] {} -> Status: {}",
                status_label(&result.status),
                result.link,
                result.status_code
            );
        }
    }
}

fn status_label(status: &LinkStatus) -> &'static str {
    match status {
        LinkStatus::Alive => "✓",
        LinkStatus::Dead => "✖",
        LinkStatus::Ignored => "/",
        LinkStatus::Error => "⚠",
    }
}

fn render_progress(done: usize, total: usize) {
    if total == 0 {
        return;
    }
    let width = 25;
    let filled = done * width / total;
    let empty = width.saturating_sub(filled);
    let percent = done * 100 / total;
    eprint!(
        "\rChecking... [{}{}] {}%",
        "=".repeat(filled),
        " ".repeat(empty),
        percent
    );
    if done == total {
        eprintln!();
    }
    let _ = io::stderr().flush();
}

fn write_junit(cli: &Cli, results: &[FileResult]) -> Result<()> {
    let output = cli
        .junit_output
        .clone()
        .unwrap_or_else(|| PathBuf::from("junit-results.xml"));
    let mut total_tests = 0usize;
    let mut total_failures = 0usize;
    let mut total_errors = 0usize;
    let mut total_skipped = 0usize;

    for file in results {
        total_tests += file.results.len() + usize::from(file.err.is_some());
        total_failures += file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Dead)
            .count();
        total_errors += file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Error)
            .count()
            + usize::from(file.err.is_some());
        total_skipped += file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Ignored)
            .count();
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(&format!(
        "<testsuites name=\"markdown-link-check\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"0\">\n",
        total_tests, total_failures, total_errors, total_skipped
    ));

    for file in results {
        let suite_name = suite_name(&file.name);
        let tests = file.results.len() + usize::from(file.err.is_some());
        let failures = file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Dead)
            .count();
        let errors = file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Error)
            .count()
            + usize::from(file.err.is_some());
        let skipped = file
            .results
            .iter()
            .filter(|result| result.status == LinkStatus::Ignored)
            .count();
        xml.push_str(&format!(
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"0\" timestamp=\"1970-01-01T00:00:00Z\">\n",
            escape_xml(&suite_name), tests, failures, errors, skipped
        ));
        xml.push_str("    <properties>\n");
        xml.push_str(&format!(
            "      <property name=\"file\" value=\"{}\"/>\n",
            escape_xml(&file.name)
        ));
        xml.push_str("    </properties>\n");

        if let Some(err) = &file.err {
            xml.push_str(&format!(
                "    <testcase name=\"markdown-link-check-error\" classname=\"{}\" time=\"0\"><error message=\"{}\" type=\"ProcessingError\">{}</error></testcase>\n",
                escape_xml(&suite_name), escape_xml(err), escape_xml(err)
            ));
        }

        for result in &file.results {
            xml.push_str(&format!(
                "    <testcase name=\"{}\" classname=\"{}\" time=\"0\">\n",
                escape_xml(&result.link),
                escape_xml(&suite_name)
            ));
            xml.push_str("      <properties>\n");
            xml.push_str(&format!(
                "        <property name=\"url\" value=\"{}\"/>\n",
                escape_xml(&result.link)
            ));
            xml.push_str(&format!(
                "        <property name=\"status\" value=\"{}\"/>\n",
                result.status.as_str()
            ));
            xml.push_str(&format!(
                "        <property name=\"statusCode\" value=\"{}\"/>\n",
                result.status_code
            ));
            xml.push_str("      </properties>\n");
            match result.status {
                LinkStatus::Dead => xml.push_str(&format!(
                    "      <failure message=\"{} is dead ({})\" type=\"DeadLink\">Link: {}\nStatus Code: {}\nStatus: dead</failure>\n",
                    escape_xml(&result.link), result.status_code, escape_xml(&result.link), result.status_code
                )),
                LinkStatus::Error => xml.push_str(&format!(
                    "      <error message=\"{}\" type=\"LinkCheckError\">Link: {}\nStatus Code: {}\nStatus: error</error>\n",
                    escape_xml(result.err.as_deref().unwrap_or("link check error")),
                    escape_xml(&result.link),
                    result.status_code
                )),
                LinkStatus::Ignored => xml.push_str(&format!(
                    "      <skipped message=\"Link ignored: {}\"/>\n",
                    escape_xml(&result.link)
                )),
                LinkStatus::Alive => {}
            }
            xml.push_str("    </testcase>\n");
        }
        xml.push_str("  </testsuite>\n");
    }

    xml.push_str("</testsuites>\n");
    fs::write(&output, xml)?;
    if !cli.quiet {
        println!("JUnit report written to: {}", output.display());
    }
    Ok(())
}

fn suite_name(name: &str) -> String {
    if name == "stdin" {
        return "markdown-link-check".to_owned();
    }
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name)
        .to_owned()
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
