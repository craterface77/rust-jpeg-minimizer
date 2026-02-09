use anyhow::{Context, Result};
use bytes::Bytes;
use clap::Parser;
use config::{Config, Environment, File};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageReader};
use reqwest::Url;
use serde::Deserialize;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::task;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "Strip-JPEG", version = "1.0")]
#[command(about = "Strip JPEG metadata and minimize image size.")]
struct Cli {
    inputs: Option<Vec<String>>,

    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    #[arg(short = 'o', long = "output-dir", value_name = "DIR")]
    output_dir: Option<String>,

    #[arg(short = 'q', long = "quality", value_name = "0-100")]
    quality: Option<u8>,

    #[arg(short = 'j', long = "jobs", value_name = "N")]
    jobs: Option<usize>,

    #[arg(short = 'i', long = "input-file", value_name = "FILE")]
    input_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct AppConfig {
    #[serde(default = "default_output_dir")]
    output_dir: String,
    #[serde(default = "default_quality")]
    quality: u8,
    #[serde(default)]
    jobs: Option<usize>,
}

fn default_output_dir() -> String {
    "./out".to_string()
}

fn default_quality() -> u8 {
    80
}

fn load_config(config_file: Option<&Path>) -> Result<AppConfig> {
    let mut builder = Config::builder()
        .set_default("output_dir", "./out")?
        .set_default("quality", 80)?;

    if let Some(path) = config_file {
        builder = builder.add_source(File::from(path).required(false));
    }

    builder = builder.add_source(Environment::with_prefix("STRIP_JPEG").separator("_"));

    Ok(builder.build()?.try_deserialize()?)
}

pub fn optimize_and_save(
    image_bytes: Bytes,
    output_file_name: &str,
    output_dir: &Path,
    quality: u8,
) -> Result<()> {
    let start = Instant::now();
    debug!("Starting optimization for: {}", output_file_name);

    let img: DynamicImage = ImageReader::new(io::Cursor::new(image_bytes))
        .with_guessed_format()
        .context("Failed to guess image format")?
        .decode()
        .context("Failed to decode image")?;

    let output_path = output_dir.join(output_file_name);
    let file = std::fs::File::create(&output_path)
        .with_context(|| format!("Failed to create: {:?}", output_path))?;

    let mut encoder = JpegEncoder::new_with_quality(file, quality);
    encoder
        .encode_image(&img)
        .context("Failed to encode JPEG")?;

    info!(
        "Optimized: {:?} in {:.2}ms",
        output_path,
        start.elapsed().as_secs_f64() * 1000.0
    );

    Ok(())
}

pub async fn download_file(url: &str) -> Result<(Bytes, String)> {
    let start = Instant::now();
    debug!("Downloading: {}", url);

    let file_bytes = reqwest::get(url)
        .await
        .with_context(|| format!("Failed to fetch: {}", url))?
        .bytes()
        .await
        .context("Failed to read bytes")?;

    let path = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);

    let filename = format!("{}.jpg", path.replace('/', "_"));

    debug!(
        "Downloaded {} bytes in {:.2}ms",
        file_bytes.len(),
        start.elapsed().as_secs_f64() * 1000.0
    );

    Ok((file_bytes, filename))
}

fn parse_quality(quality: u8) -> Result<u8> {
    match quality {
        q @ 1..=100 => Ok(q),
        0 => Err(anyhow::anyhow!("Quality cannot be 0")),
        q => Err(anyhow::anyhow!("Quality {} exceeds 100", q)),
    }
}

fn is_valid_image_file(path: &Path) -> bool {
    path.exists()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| matches!(ext.to_lowercase().as_str(), "jpg" | "jpeg"))
            .unwrap_or(false)
}

async fn parse_files_from_input(list: Vec<String>) -> (Vec<String>, Vec<(Bytes, String)>) {
    let mut links = Vec::new();
    let mut locals = Vec::new();

    for item in list {
        if Url::parse(&item).is_ok() {
            links.push(item);
        } else {
            let path = Path::new(&item);
            if is_valid_image_file(path) {
                match tokio::fs::read(path).await {
                    Ok(data) => {
                        locals.push((data.into(), item));
                    }
                    Err(e) => {
                        error!("Failed to read {}: {}", item, e);
                    }
                }
            } else {
                warn!("Skipping invalid: {}", item);
            }
        }
    }

    info!(
        "Found {} URLs and {} local files",
        links.len(),
        locals.len()
    );
    (links, locals)
}

async fn process_images(
    files: Vec<(Bytes, String)>,
    output_dir: &Path,
    quality: u8,
    semaphore: Arc<Semaphore>,
) -> Result<()> {
    let mut tasks = Vec::new();

    for (bytes, filename) in files {
        let sem = semaphore.clone();
        let output_dir = output_dir.to_path_buf();
        let filename_for_task = filename.clone();

        let wait_start = Instant::now();
        let permit = sem.acquire_owned().await?;

        debug!(
            "Acquired permit for {} (waited {:.2}ms)",
            filename,
            wait_start.elapsed().as_secs_f64() * 1000.0
        );

        let handler = task::spawn_blocking(move || {
            let _permit = permit;
            optimize_and_save(bytes, &filename_for_task, &output_dir, quality)
        });

        tasks.push((filename, handler));
    }

    let mut successful = 0;
    let mut failed = 0;

    for (filename, task) in tasks {
        match task.await? {
            Ok(_) => successful += 1,
            Err(e) => {
                error!("Failed {}: {}", filename, e);
                failed += 1;
            }
        }
    }

    info!("Processed: {} successful, {} failed", successful, failed);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let start = Instant::now();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    info!("Strip-JPEG v1.0 started");

    let cli = Cli::parse();
    let config = load_config(cli.config.as_deref())?;

    // Merge config with CLI (CLI takes priority)
    let output_dir = PathBuf::from(cli.output_dir.unwrap_or(config.output_dir));
    let quality = parse_quality(cli.quality.unwrap_or(config.quality))?;
    let jobs = cli.jobs.or(config.jobs).unwrap_or_else(|| {
        thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });

    // Create output directory
    if !output_dir.exists() {
        std::fs::create_dir_all(&output_dir)
            .with_context(|| format!("Failed to create: {:?}", output_dir))?;
    }

    // Parse inputs
    let file_list: Vec<String> = cli
        .inputs
        .unwrap_or_else(|| io::stdin().lines().filter_map(|l| l.ok()).collect());

    if file_list.is_empty() {
        anyhow::bail!("No inputs provided");
    }

    let (links, local_files) = parse_files_from_input(file_list).await;

    if links.is_empty() && local_files.is_empty() {
        anyhow::bail!("No valid inputs found");
    }

    let semaphore = Arc::new(Semaphore::new(jobs));

    // Process local files
    info!("Processing {} local files", local_files.len());
    process_images(local_files, &output_dir, quality, semaphore.clone()).await?;

    // Download and process URLs
    if !links.is_empty() {
        info!("Downloading {} URLs", links.len());

        let mut download_tasks = Vec::new();
        for url in links {
            download_tasks.push(tokio::spawn(async move { download_file(&url).await }));
        }

        let mut downloaded = Vec::new();
        for task in download_tasks {
            match task.await? {
                Ok(file) => downloaded.push(file),
                Err(e) => error!("Download failed: {}", e),
            }
        }

        info!("Processing {} downloaded files", downloaded.len());
        process_images(downloaded, &output_dir, quality, semaphore).await?;
    }

    info!("Completed in {:.2}s", start.elapsed().as_secs_f64());
    Ok(())
}

