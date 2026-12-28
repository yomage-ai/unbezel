//! Fixed, read-only desktop probe. Called only after the same policy check as a shell job.

use crate::shell::execute_local_command;
use serde_json::{Value, json};
use unbezel_proto::{CommandOutcome, RemoteCommandRequest};

#[cfg(not(windows))]
const PROBE: &str = r#"
export LC_ALL=C
printf 'hostname=%s\narch=%s\n' "$(hostname)" "$(uname -m)"
if [ "$(uname -s)" = Darwin ]; then
    printf 'os=macOS %s\n' "$(sw_vers -productVersion)"
    printf 'cpu=%s\n' "$(sysctl -n machdep.cpu.brand_string)"
    printf 'model=%s\n' "$(sysctl -n hw.model)"
    printf 'memory_bytes=%s\n' "$(sysctl -n hw.memsize)"
else
    printf 'os=%s\n' "$(uname -sr)"
    printf 'model=%s\n' "$(cat /sys/class/dmi/id/product_name 2>/dev/null)"
    awk -F ': ' '/^model name/ {print "cpu=" $2; exit}' /proc/cpuinfo
    awk '/^MemTotal/ {printf "memory_bytes=%.0f\n", $2 * 1024}' /proc/meminfo
fi
df -Pk / | awk 'NR == 2 {printf "disk_free_bytes=%.0f\n", $4 * 1024}'
"#;

#[cfg(windows)]
const PROBE: &str = r#"
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$system = Get-CimInstance Win32_ComputerSystem
$os = Get-CimInstance Win32_OperatingSystem
$disk = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$env:SystemDrive'"
"hostname=$env:COMPUTERNAME"
"arch=$env:PROCESSOR_ARCHITECTURE"
"os=$($os.Caption) $($os.Version)"
"cpu=$((Get-CimInstance Win32_Processor | Select-Object -First 1).Name)"
"model=$($system.Model)"
"memory_bytes=$($system.TotalPhysicalMemory)"
"disk_free_bytes=$($disk.FreeSpace)"
"#;

pub(crate) async fn inspect(target: String) -> Result<Value, String> {
    let (_cancel, rx) = tokio::sync::watch::channel(false);
    let result = execute_local_command(
        RemoteCommandRequest {
            command: PROBE.to_owned(),
            args: vec![],
            use_shell: true,
            request_id: 0,
            cwd: None,
            timeout_ms: 12_000,
        },
        target,
        "local".to_owned(),
        rx,
        std::sync::Arc::new(|_, _| {}),
    )
    .await;
    if result.outcome != CommandOutcome::Completed || result.exit_code != Some(0) {
        return Err(format!("device probe failed: {:?}", result.outcome));
    }
    let mut value = json!({
        "id":result.target_device,"execution_account":result.execution_account,
        "command_exec":true,"online":true,"version":env!("CARGO_PKG_VERSION"),
        "tasks":true, "secret_env":true,
    });
    for (k, v) in result
        .stdout
        .lines()
        .filter_map(|line| line.split_once('='))
    {
        match k {
            "hostname" | "model" | "os" | "arch" | "cpu" if !v.trim().is_empty() => {
                value[k] = json!(v.trim().chars().take(256).collect::<String>());
            }
            "memory_bytes" | "disk_free_bytes" => {
                if let Ok(bytes) = v.trim().parse::<u64>() {
                    value[k] = json!(bytes);
                    value[k.replace("_bytes", "_gib")] =
                        json!((bytes as f64 / 1_073_741_824.0 * 10.0).round() / 10.0);
                }
            }
            _ => {}
        }
    }
    Ok(value)
}
