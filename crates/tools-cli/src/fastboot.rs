use anyhow::{Context, Result, bail};
use hm_fastboot::nusb::{
    ExtractPartEvent, FlashEvent, NusbFastBoot, clean_device_string, require_single_device,
};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

pub async fn devices() -> Result<()> {
    let devices = hm_fastboot::nusb::devices()
        .await
        .context("failed to enumerate USB devices")?;
    let mut found = false;
    for info in devices {
        found = true;
        let product = display_device_string(info.product_string());
        let serial = display_device_string(info.serial_number());
        println!(
            "{:>3}:{:<3}  {:#06x}:{:#06x}  {}  serial={}",
            info.bus_id(),
            info.device_address(),
            info.vendor_id(),
            info.product_id(),
            product,
            serial,
        );
    }
    if !found {
        bail!("cannot find fastboot devices");
    }
    Ok(())
}

pub async fn get_var(var: &str) -> Result<()> {
    let mut fb = open_only().await?;
    let value = fb
        .get_var(var)
        .await
        .with_context(|| format!("read {var} fail"))?;
    println!("{var}: {value}");
    Ok(())
}

pub async fn flash(partition: &str, image: &Path, no_ultraflash: bool) -> Result<()> {
    let mut fb = open_only().await?;

    let mut progress = |event: FlashEvent<'_>| match event {
        FlashEvent::Message(msg) => println!("{msg}"),
        FlashEvent::Part { index, total } => println!("Progress: {index}/{total} parts completed"),
    };
    let started = Instant::now();
    fb.flash_image(partition, image, no_ultraflash, &mut progress)
        .await
        .with_context(|| format!("failed to flash {} to {}", image.display(), partition))?;
    println!("Flash completed in {:.2}s", started.elapsed().as_secs_f64());
    Ok(())
}

pub async fn upload_memory(params: &str, output: &Path) -> Result<()> {
    let (address, length) = params
        .split_once(':')
        .context("upload-memory parameters must be ADDRESS:LENGTH")?;
    if address.is_empty() || length.is_empty() || length.contains(':') {
        bail!("upload-memory parameters must be ADDRESS:LENGTH");
    }
    parse_hex_u64(address).with_context(|| format!("invalid upload-memory address: {address}"))?;
    let size =
        parse_hex_u32(length).with_context(|| format!("invalid upload-memory length: {length}"))?;

    let mut fb = open_only().await?;
    let data = fb
        .upload_memory(params, size)
        .await
        .with_context(|| format!("failed to upload memory range {params}"))?;
    let mut file = File::create(output)
        .with_context(|| format!("failed to create output file {}", output.display()))?;
    file.write_all(&data)
        .with_context(|| format!("failed to write output file {}", output.display()))?;
    println!(
        "Uploaded memory range {params} to {} ({} bytes)",
        output.display(),
        data.len()
    );
    Ok(())
}

pub async fn upload_storage(params: &str, output: &Path) -> Result<()> {
    let (offset, length) = params
        .split_once(':')
        .context("upload-storage parameters must be OFFSET:LENGTH")?;
    if offset.is_empty() || length.is_empty() || length.contains(':') {
        bail!("upload-storage parameters must be OFFSET:LENGTH");
    }
    parse_hex_u64(offset).with_context(|| format!("invalid upload-storage offset: {offset}"))?;
    let size = parse_hex_u32(length)
        .with_context(|| format!("invalid upload-storage length: {length}"))?;

    let mut fb = open_only().await?;
    let data = fb
        .upload_storage(params, size)
        .await
        .with_context(|| format!("failed to upload storage range {params}"))?;
    let mut file = File::create(output)
        .with_context(|| format!("failed to create output file {}", output.display()))?;
    file.write_all(&data)
        .with_context(|| format!("failed to write output file {}", output.display()))?;
    println!(
        "Uploaded storage range {params} to {} ({} bytes)",
        output.display(),
        data.len()
    );
    Ok(())
}

pub async fn extract_part(partition: &str, output: &Path) -> Result<()> {
    let mut fb = open_only().await?;
    let mut progress = |event| match event {
        ExtractPartEvent::Started(range) => println!(
            "Partition {partition}: offset=0x{:x}, length=0x{:x} ({} bytes)",
            range.offset, range.length, range.length
        ),
        ExtractPartEvent::Progress { written, total } => {
            println!("Progress: {written}/{total} bytes")
        }
    };
    let range = fb
        .extract_part(partition, output, &mut progress)
        .await
        .with_context(|| {
            format!(
                "failed to extract partition {partition} to {}",
                output.display()
            )
        })?;
    println!(
        "Extracted partition {partition} to {} ({} bytes)",
        output.display(),
        range.length
    );
    Ok(())
}

pub async fn analyse_storage() -> Result<()> {
    let mut fb = open_only().await?;
    let head = fb
        .read_storage_head()
        .await
        .context("failed to read the storage head")?;
    let info = common::formats::gpt::parse_storage_head(&head)
        .context("failed to parse the device GPT from the storage head")?;

    for table in &info.tables {
        let header = &table.header;
        println!(
            "GPT table: header at 0x{:X}, entries at 0x{:X}, block size {}",
            table.image_offset, table.entry_array_offset, table.block_size
        );
        println!("  disk guid  = {}", header.disk_guid);
        println!(
            "  usable lba = 0x{:X}-0x{:X}",
            header.first_usable_lba, header.last_usable_lba
        );
        println!(
            "  entries    = {} x {} bytes",
            header.partition_entry_count, header.partition_entry_size
        );
        println!("--- GPT partitions ({}) ---", table.partitions.len());
        println!(
            "{:>3}  {:<24} {:>12}  {:>12}  {:>10}",
            "idx", "name", "start byte", "end byte", "size"
        );
        for partition in &table.partitions {
            let start = partition.first_lba * table.block_size;
            let end = (partition.last_lba + 1) * table.block_size;
            println!(
                "{:>3}  {:<24} 0x{:011X}  0x{:011X}  {:>10}",
                partition.index,
                partition.name,
                start,
                end,
                format_size(partition.byte_len(table.block_size)),
            );
        }
    }
    Ok(())
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {UNITS}", UNITS = UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn parse_hex_u32(value: &str) -> Result<u32, std::num::ParseIntError> {
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u32::from_str_radix(value, 16)
}

fn parse_hex_u64(value: &str) -> Result<u64, std::num::ParseIntError> {
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u64::from_str_radix(value, 16)
}

pub async fn erase(partition: &str) -> Result<()> {
    let mut fb = open_only().await?;
    fb.erase(partition)
        .await
        .with_context(|| format!("failed to erase partition {partition}"))?;
    println!("Erased {partition}");
    Ok(())
}

pub async fn reboot_bootloader() -> Result<()> {
    let mut fb = open_only().await?;
    fb.reboot_bootloader()
        .await
        .context("failed to reboot into bootloader")?;
    println!("Reboot into bootloader command sent");
    Ok(())
}

pub async fn reboot_recovery() -> Result<()> {
    let mut fb = open_only().await?;
    fb.reboot_recovery()
        .await
        .context("failed to reboot into recovery")?;
    println!("Reboot into recovery command sent");
    Ok(())
}

pub async fn reboot_fastboot() -> Result<()> {
    let mut fb = open_only().await?;
    fb.reboot_fastboot()
        .await
        .context("failed to reboot into fastboot")?;
    println!("Reboot into fastboot command sent");
    Ok(())
}

pub async fn continue_boot() -> Result<()> {
    let mut fb = open_only().await?;
    fb.continue_boot()
        .await
        .context("failed to send continue command")?;
    println!("Continue command sent");
    Ok(())
}

pub async fn reboot() -> Result<()> {
    let mut fb = open_only().await?;
    fb.reboot().await.context("failed to send reboot command")?;
    println!("Reboot command sent");
    Ok(())
}

pub async fn oem(args: &[String]) -> Result<()> {
    let mut fb = open_only().await?;
    let command = args.join(" ");
    let lines = fb
        .oem(&command)
        .await
        .with_context(|| format!("failed to send OEM command: {command}"))?;
    for line in lines {
        println!("{line}");
    }
    println!("OEM command completed");
    Ok(())
}

async fn open_only() -> Result<NusbFastBoot> {
    let devices = hm_fastboot::nusb::devices()
        .await
        .context("failed to enumerate USB devices")?;
    let info = require_single_device(devices)?;
    let product = display_device_string(info.product_string());
    eprintln!(
        "Using device {}:{} ({})",
        info.bus_id(),
        info.device_address(),
        product,
    );
    NusbFastBoot::from_info(&info)
        .await
        .context("failed to open fastboot device (administrator privileges or a WinUSB driver may be required)")
}

fn display_device_string(value: Option<&str>) -> String {
    value
        .map(|value| clean_device_string(value).unwrap_or_else(|| value.to_owned()))
        .unwrap_or_default()
}
