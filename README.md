# markdown-link-check-rust

A Rust command line tool and library for checking links in Markdown files.

It extracts Markdown links, image links, and selected HTML links, then reports
whether each target is alive, dead, ignored, or errored. It supports HTTP(S),
local `file://` links, relative file links, `mailto:` links, and in-page heading
anchors.

## Features

- Markdown, image, and HTML anchor link extraction
- GitHub-style heading anchor checks
- Local file and remote HTTP(S) checks
- `mailto:` validation
- Ignore and replacement patterns from JSON config
- `{{BASEURL}}` and `{{env.NAME}}` replacement support
- URL-specific HTTP headers
- HTTP 429 retry support
- Custom alive status codes
- Default and JUnit XML reporters
- Recursive directory scanning
- stdin, local file, directory, and remote URL inputs

## Install

Install from a local checkout:

```sh
cargo install --path .
```

Build a release binary:

```sh
cargo build --release
```

The binary will be available at:

```sh
target/release/markdown-link-check
```

The npm package is a source package for the Rust implementation. Installing it
requires a Rust toolchain and builds the release binary during `npm install`.

## Usage

Check one Markdown file:

```sh
markdown-link-check README.md
```

Check a directory recursively:

```sh
markdown-link-check docs
```

Read Markdown from stdin:

```sh
cat README.md | markdown-link-check
```

Check a remote Markdown file:

```sh
markdown-link-check https://raw.githubusercontent.com/nktkt/markdown-link-check-rust/main/README.md
```

Show detailed status output:

```sh
markdown-link-check --verbose README.md
```

Only print failures:

```sh
markdown-link-check --quiet README.md
```

Generate a JUnit report:

```sh
markdown-link-check --reporters junit --junit-output link-check.xml README.md
```

## CLI Options

```text
Usage: markdown-link-check [OPTIONS] [filenamesOrDirectorynamesOrUrls]...

Options:
  -p, --progress
  -c, --config <CONFIG>
  -q, --quiet
  -v, --verbose
  -i, --ignore <IGNORE>
  -a, --alive <ALIVE>
  -r, --retry
      --reporters <REPORTERS>
      --projectBaseUrl <PROJECT_BASE_URL>
      --junit-output <JUNIT_OUTPUT>
  -h, --help
  -V, --version
```

## Configuration

Pass a JSON config file with `--config`.

```json
{
  "projectBaseUrl": "file:///path/to/project",
  "ignorePatterns": [
    {
      "pattern": "^https://example.invalid"
    }
  ],
  "replacementPatterns": [
    {
      "pattern": "^/",
      "replacement": "{{BASEURL}}/"
    },
    {
      "pattern": "images/(?<filename>.*)",
      "replacement": "assets/$<filename>"
    }
  ],
  "httpHeaders": [
    {
      "urls": ["https://example.com"],
      "headers": {
        "Authorization": "Basic Zm9vOmJhcg=="
      }
    }
  ],
  "timeout": "20s",
  "retryOn429": true,
  "retryCount": 5,
  "fallbackRetryDelay": "30s",
  "aliveStatusCodes": [200, 206]
}
```

Supported config fields:

- `baseUrl`: base URL for relative links
- `projectBaseUrl`: URL used for `{{BASEURL}}` replacement
- `ignorePatterns`: regular expressions for links to skip
- `replacementPatterns`: regular expression replacements before checking links
- `httpHeaders`: headers applied when a checked link starts with a configured URL
- `timeout`: request timeout, such as `2000ms`, `20s`, or `1m`
- `ignoreDisable`: ignore inline disable comments when `true`
- `retryOn429`: retry HTTP 429 responses when `true`
- `retryCount`: number of 429 retries
- `fallbackRetryDelay`: retry delay when `Retry-After` is missing or invalid
- `aliveStatusCodes`: HTTP status codes treated as alive

## Disable Comments

Use HTML comments to skip links in part of a Markdown file:

```md
<!-- markdown-link-check-disable -->
[ignored](https://example.invalid)
<!-- markdown-link-check-enable -->

<!-- markdown-link-check-disable-next-line -->
[ignored](https://example.invalid)

[ignored](https://example.invalid) <!-- markdown-link-check-disable-line -->
```

## Library Usage

```rust
use markdown_link_check::{check_markdown, CheckOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let results = check_markdown(
        "[Rust](https://www.rust-lang.org)",
        CheckOptions::default(),
    )
    .await?;

    for result in results {
        println!("{} is {}", result.link, result.status.as_str());
    }

    Ok(())
}
```

## Development

Run the full local verification suite:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release
cargo build --release
```

The npm compatibility scripts call the Rust toolchain:

```sh
npm run build
npm test
```

## Docker

Build the container image:

```sh
docker build -t markdown-link-check-rust .
```

Run it against the current directory:

```sh
docker run --rm -v "$PWD:/work:ro" markdown-link-check-rust /work/README.md
```

## License

ISC. See [LICENSE.md](LICENSE.md).
