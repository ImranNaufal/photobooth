use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{error, info};

pub trait PrinterProvider: Send + Sync {
    fn print_image(&self, image_path: &Path, is_strip_2x6: bool, copies: u8) -> anyhow::Result<()>;

    /// Queries the printer spooler status (e.g. Ready, Offline, Paper Out / Jam)
    #[allow(dead_code)]
    fn check_status(&self, _is_strip_2x6: bool) -> anyhow::Result<String> {
        Ok("Ready".to_string())
    }
}

/// MockPrinter simulates hardware spooling by copying to output/mock_prints/
pub struct MockPrinter;

impl MockPrinter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MockPrinter {
    fn default() -> Self {
        Self::new()
    }
}

impl PrinterProvider for MockPrinter {
    fn print_image(&self, image_path: &Path, is_strip_2x6: bool, copies: u8) -> anyhow::Result<()> {
        info!(
            "MockPrinter received print job: {:?}, strip_2x6: {}, copies: {}",
            image_path, is_strip_2x6, copies
        );

        // Simulate spooling delay
        sleep(Duration::from_millis(1500));

        let mock_out_dir = Path::new("output/mock_prints");
        fs::create_dir_all(mock_out_dir)?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        for i in 1..=copies {
            let filename = format!(
                "PRINT_{}_copy{}_{}",
                now,
                i,
                image_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("output.jpg")
            );
            let dest = mock_out_dir.join(filename);
            fs::copy(image_path, &dest)?;
            info!("Mock print spooled to {:?}", dest);
        }

        Ok(())
    }
}

/// DnpRx1hsPrinter controls the physical DNP DS-RX1HS dye-sublimation photo printer
pub struct DnpRx1hsPrinter {
    pub default_printer_name: String,
    pub strip_preset_printer_name: String,
    pub high_quality: Arc<AtomicBool>,
}

impl DnpRx1hsPrinter {
    pub fn new(default_printer: String, strip_preset: String) -> Self {
        Self::with_quality(default_printer, strip_preset, Arc::new(AtomicBool::new(true)))
    }

    pub fn with_quality(
        default_printer: String,
        strip_preset: String,
        high_quality: Arc<AtomicBool>,
    ) -> Self {
        Self {
            default_printer_name: default_printer,
            strip_preset_printer_name: strip_preset,
            high_quality,
        }
    }

    /// Cancels leftover offline/errored/stale (>5 min) Windows Print Spooler jobs so old sheets never ambush on reconnect.
    pub fn purge_stale_jobs(primary: &str, strip: &str) {
        let primary_esc = primary.replace('\'', "''");
        let strip_esc = strip.replace('\'', "''");
        let ps_cmd = format!(
            "$cutoff = (Get-Date).AddMinutes(-5); foreach ($pn in @('{p}','{s}') | Select-Object -Unique) {{ if ([string]::IsNullOrWhiteSpace($pn)) {{ continue }}; Get-PrintJob -PrinterName $pn -ErrorAction SilentlyContinue | Where-Object {{ $_.JobStatus -match 'Error|Offline|Restarted' -or $_.SubmittedTime -lt $cutoff }} | ForEach-Object {{ Remove-PrintJob -InputObject $_ -ErrorAction SilentlyContinue; Write-Output \"Purged stale job $($_.Id) on $pn\" }} }}",
            p = primary_esc,
            s = strip_esc
        );

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            if let Ok(out) = Command::new("powershell")
                .args(["-NoProfile", "-Command", &ps_cmd])
                .creation_flags(0x08000000)
                .output()
            {
                let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !msg.is_empty() {
                    info!("Spooler startup cleanup: {}", msg);
                }
            }
        }
    }
}

impl PrinterProvider for DnpRx1hsPrinter {
    #[allow(dead_code)]
    fn check_status(&self, is_strip_2x6: bool) -> anyhow::Result<String> {
        let target_printer = if is_strip_2x6 {
            &self.strip_preset_printer_name
        } else {
            &self.default_printer_name
        };

        // Fast path via CanonBridge winspool check (<2ms)
        if let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
        {
            if let Ok(resp) = client
                .get("http://127.0.0.1:5513/printer/status")
                .query(&[
                    ("printer", target_printer.as_str()),
                    ("fallback", self.default_printer_name.as_str()),
                ])
                .send()
            {
                if resp.status().is_success() {
                    let text = resp.text().unwrap_or_default().trim().to_string();
                    if text.starts_with("Ready:") {
                        return Ok("Ready".to_string());
                    }
                    if !text.is_empty() {
                        return Ok(text);
                    }
                }
            }
        }

        let target_esc = target_printer.replace('\'', "''");
        let ps_cmd = format!(
            "$p = Get-CimInstance Win32_Printer -Filter \"Name = '{}'\" -ErrorAction SilentlyContinue; if ($null -eq $p) {{ 'NotFound' }} elseif ($p.WorkOffline -or $p.PrinterStatus -eq 7 -or $p.ExtendedPrinterStatus -eq 7 -or $p.Status -eq 'Unknown') {{ 'Offline' }} elseif ($p.PrinterStatus -eq 1 -or ($p.DetectedErrorState -ne 0 -and $p.DetectedErrorState -ne 2)) {{ 'Error: Paper Out or Jam' }} else {{ 'Ready' }}",
            target_esc
        );

        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-Command", &ps_cmd]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let output = cmd.output();

        match output {
            Ok(out) => {
                let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if status.is_empty() {
                    Ok("NotFound".to_string())
                } else {
                    Ok(status)
                }
            }
            Err(_) => Ok("Offline".to_string()),
        }
    }

    fn print_image(&self, image_path: &Path, is_strip_2x6: bool, copies: u8) -> anyhow::Result<()> {
        let abs_path = if image_path.is_absolute() {
            image_path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(image_path)
        };

        if !abs_path.exists() {
            anyhow::bail!("Print image not found: {:?}", abs_path);
        }

        let target_printer = if is_strip_2x6 {
            &self.strip_preset_printer_name
        } else {
            &self.default_printer_name
        };

        info!(
            "Dispatching print job to target printer '{}' (fallback '{}') for image {:?}",
            target_printer, self.default_printer_name, abs_path
        );

        let clean_path = abs_path.to_string_lossy().replace('/', "\\");
        let num_copies = copies.clamp(1, 99);
        let hq = self.high_quality.load(Ordering::Relaxed);

        // Fast path: dispatch through already-warm CanonBridge .NET process (checks WorkOffline BEFORE spooling)
        if let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(20 + num_copies as u64 * 2))
            .build()
        {
            if let Ok(resp) = client
                .get("http://127.0.0.1:5513/print")
                .query(&[
                    ("path", clean_path.as_str()),
                    ("printer", target_printer),
                    ("fallback", self.default_printer_name.as_str()),
                    ("copies", &num_copies.to_string()),
                    ("strip", if is_strip_2x6 { "1" } else { "0" }),
                    ("hq", if hq { "1" } else { "0" }),
                ])
                .send()
            {
                if resp.status().is_success() {
                    info!("Successfully spooled print job via CanonBridge to '{}'", target_printer);
                    return Ok(());
                }
                let status = resp.status();
                let body = resp.text().unwrap_or_default();
                // Do NOT fall back to PowerShell if CanonBridge explicitly refused because printer is Offline/NotFound/Fault
                if status.as_u16() == 503
                    || body.contains("Offline")
                    || body.contains("not found")
                    || body.contains("Error:")
                    || body.contains("not queued")
                {
                    tracing::warn!("Print aborted without queueing: {}", body);
                    anyhow::bail!("{}", body);
                }
                tracing::warn!("CanonBridge /print returned {} ({}), falling back to PowerShell PrintDocument", status, body);
            }
        }

        // Fallback: Native Windows .NET System.Drawing.Printing.PrintDocument via PowerShell
        // Refuse to queue if printer is unplugged / offline / in error state
        let ps_script = format!(
            r#"
Add-Type -AssemblyName System.Drawing
$target = '{target_printer}'
$printers = Get-Printer | Select-Object -ExpandProperty Name
if ($printers -notcontains $target) {{
    $target = '{default_printer}'
}}
$wmiP = Get-CimInstance Win32_Printer -Filter "Name = '$($target -replace "'","''")'" -ErrorAction SilentlyContinue
if ($null -eq $wmiP) {{
    throw "Printer '$target' not found — not queued"
}}
if ($wmiP.WorkOffline -or $wmiP.PrinterStatus -eq 7 -or $wmiP.ExtendedPrinterStatus -eq 7 -or $wmiP.Status -eq 'Unknown') {{
    throw "Printer '$target' is Offline/unplugged — not queued"
}}
if ($wmiP.PrinterStatus -eq 1 -or ($wmiP.DetectedErrorState -ne 0 -and $wmiP.DetectedErrorState -ne 2)) {{
    throw "Printer '$target' is in error state (Paper Out/Jam) — not queued"
}}
$img = [System.Drawing.Image]::FromFile('{clean_path}')
$imgIsLandscape = $img.Width -gt $img.Height
$isStrip = {is_strip_ps}
for ($i = 0; $i -lt {num_copies}; $i++) {{
    $pd = New-Object System.Drawing.Printing.PrintDocument
    $pd.PrinterSettings.PrinterName = $target
    $pd.DefaultPageSettings.Margins = New-Object System.Drawing.Printing.Margins(0, 0, 0, 0)
    $pd.OriginAtMargins = $false
    $exactPref = if ($imgIsLandscape) {{ "(6x4)" }} else {{ "PR (4x6)" }}
    $chosenPz = $pd.PrinterSettings.PaperSizes | Where-Object {{ $_.PaperName -eq $exactPref }} | Select-Object -First 1
    if ($chosenPz) {{ $pd.DefaultPageSettings.PaperSize = $chosenPz }}
    $paper = $pd.DefaultPageSettings.PaperSize
    $paperIsLandscape = ($null -ne $paper) -and ($paper.Width -gt $paper.Height)
    $pd.DefaultPageSettings.Landscape = ($imgIsLandscape -ne $paperIsLandscape)
    $pd.add_PrintPage({{
        param($sender, $e)
        $e.Graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $e.Graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $pageIsLandscape = $e.PageBounds.Width -gt $e.PageBounds.Height
        $drawImg = $img
        $rotated = $false
        if ($pageIsLandscape -ne ($img.Width -gt $img.Height)) {{
            $drawImg = $img.Clone()
            $drawImg.RotateFlip([System.Drawing.RotateFlipType]::Rotate90FlipNone)
            $rotated = $true
        }}
        try {{
            $bg = [System.Drawing.Color]::White
            if (($drawImg -is [System.Drawing.Bitmap]) -and $drawImg.Width -gt 4 -and $drawImg.Height -gt 4) {{
                $bg = $drawImg.GetPixel(2, 2)
            }}
            $brush = New-Object System.Drawing.SolidBrush($bg)
            $e.Graphics.FillRectangle($brush, $e.PageBounds)
            $brush.Dispose()
            $insetX = if ($e.PageBounds.Width -gt 380) {{ [Math]::Max(4, [int][Math]::Round($e.PageBounds.Width * 0.015)) }} else {{ 0 }}
            $insetY = if ($e.PageBounds.Height -gt 380) {{ [Math]::Max(4, [int][Math]::Round($e.PageBounds.Height * 0.012)) }} else {{ 0 }}
            $rect = New-Object System.Drawing.Rectangle(($e.PageBounds.X + $insetX), ($e.PageBounds.Y + $insetY), [Math]::Max(10, $e.PageBounds.Width - ($insetX * 2)), [Math]::Max(10, $e.PageBounds.Height - ($insetY * 2)))
            $e.Graphics.DrawImage($drawImg, $rect)
        }} finally {{
            if ($rotated) {{ $drawImg.Dispose() }}
        }}
        $e.HasMorePages = $false
    }})
    $pd.Print()
    $pd.Dispose()
}}
$img.Dispose()
"#,
            target_printer = target_printer,
            default_printer = self.default_printer_name,
            clean_path = clean_path,
            num_copies = num_copies,
            is_strip_ps = if is_strip_2x6 { "$true" } else { "$false" }
        );

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let output = Command::new("powershell")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_script])
                .creation_flags(0x08000000) // CREATE_NO_WINDOW
                .output()?;

            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr);
                error!("Native print spooling error: {}", err);
                anyhow::bail!("Print error: {}", err);
            }
        }

        info!("Successfully sent print job to '{}'", target_printer);
        Ok(())
    }
}
