use std::collections::HashMap;
use std::fmt;
use thiserror::Error;

/// Result of evaluating an iPXE script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpxeAction {
    /// Boot the resolved kernel, zero or more initrds, and kernel command line.
    Boot(BootSpec),
    /// Chain-load another iPXE script at the given URL.
    Chain { url: String, autofree: bool },
    /// Script exited cleanly without invoking `boot` or `chain`.
    Exit,
}

/// Resolved Linux boot artifacts produced by evaluating an iPXE script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSpec {
    pub kernel_url: String,
    pub initrd_urls: Vec<String>,
    pub cmdline: String,
    pub echo_log: Vec<String>,
}

#[derive(Debug, Error)]
pub enum IpxeError {
    #[error("missing #!ipxe header")]
    MissingHeader,
    #[error("label not found: {0}")]
    LabelNotFound(String),
    #[error("exceeded maximum instruction steps ({0}) — possible infinite loop")]
    MaxStepsExceeded(usize),
    #[error("boot requested without a kernel")]
    MissingKernel,
    #[error("invalid syntax at line {line}: {message}")]
    Syntax { line: usize, message: String },
}

/// Evaluation context carrying predefined iPXE variables (such as `mac`, `arch`,
/// `ip`, `hostname`) and step limits.
#[derive(Debug, Clone)]
pub struct EvalContext {
    pub vars: HashMap<String, String>,
    pub max_steps: usize,
}

impl Default for EvalContext {
    fn default() -> Self {
        Self {
            vars: HashMap::new(),
            max_steps: 2048,
        }
    }
}

impl EvalContext {
    pub fn with_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }
}

#[derive(Debug, Clone)]
struct ScriptLine {
    line_no: usize,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Always,
    And,
    Or,
}

#[derive(Debug, Clone)]
struct Segment {
    combinator: Combinator,
    tokens: Vec<String>,
}

/// Evaluate a Tinkerbell/Smee-compatible iPXE script.
///
/// Supported subset:
/// - `#!ipxe` header and `#` comments
/// - `\` line continuations
/// - `set <name>[:type] <value...>`, `clear <name>`, `inc <name>`
/// - `${var}` variable interpolation
/// - `:label` and `goto <label>`
/// - `&&`, `||`, and `;` statement chaining
/// - `iseq <a> <b>`
/// - `echo`, `sleep` (no-op in evaluator), `nslookup` (stubbed failure/pass),
///   `imgfree`, `exit`
/// - `kernel [--name <n>] <url> [cmdline...]`, `imgargs <cmdline...>`,
///   `initrd [--name <n>] <url>`, `chain [--autofree] <url>`, `boot`
pub fn evaluate(script: &str, ctx: &EvalContext) -> Result<IpxeAction, IpxeError> {
    let lines = preprocess_lines(script)?;
    let mut labels: HashMap<String, usize> = HashMap::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.text.trim();
        if let Some(label) = trimmed.strip_prefix(':') {
            let name = label.trim();
            if !name.is_empty() {
                labels.insert(name.to_string(), idx);
            }
        }
    }

    let mut vars = ctx.vars.clone();
    let mut kernel_url: Option<String> = None;
    let mut kernel_args: Vec<String> = Vec::new();
    let mut initrd_urls: Vec<String> = Vec::new();
    let mut echo_log: Vec<String> = Vec::new();

    let mut pc: usize = 0;
    let mut steps: usize = 0;

    while pc < lines.len() {
        steps += 1;
        if steps > ctx.max_steps {
            return Err(IpxeError::MaxStepsExceeded(ctx.max_steps));
        }

        let line = &lines[pc];
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(':') {
            pc += 1;
            continue;
        }

        let segments = split_segments(trimmed, line.line_no)?;
        let mut last_ok = true;
        let mut jumped = false;

        for seg in segments {
            let should_run = match seg.combinator {
                Combinator::Always => true,
                Combinator::And => last_ok,
                Combinator::Or => !last_ok,
            };
            if !should_run || seg.tokens.is_empty() {
                continue;
            }

            let expanded: Vec<String> = seg.tokens.iter().map(|t| expand_vars(t, &vars)).collect();
            let cmd = expanded[0].as_str();
            let args = &expanded[1..];

            match cmd {
                "set" => {
                    if let Some(raw_name) = args.first() {
                        let (name, kind) = split_typed_var(raw_name);
                        let value = args[1..].join(" ");
                        if kind == Some("ipv4") && value.parse::<std::net::Ipv4Addr>().is_err() {
                            last_ok = false;
                        } else {
                            vars.insert(name.to_string(), value);
                            last_ok = true;
                        }
                    } else {
                        last_ok = false;
                    }
                }
                "clear" => {
                    if let Some(raw_name) = args.first() {
                        let (name, _) = split_typed_var(raw_name);
                        vars.remove(name);
                    }
                    last_ok = true;
                }
                "inc" => {
                    if let Some(raw_name) = args.first() {
                        let (name, _) = split_typed_var(raw_name);
                        let cur: i64 = vars.get(name).and_then(|v| v.parse().ok()).unwrap_or(0);
                        vars.insert(name.to_string(), (cur + 1).to_string());
                        last_ok = true;
                    } else {
                        last_ok = false;
                    }
                }
                "iseq" => {
                    let a = args.first().map(String::as_str).unwrap_or("");
                    let b = args.get(1).map(String::as_str).unwrap_or("");
                    last_ok = a == b;
                }
                "isset" => {
                    let v = args.first().map(String::as_str).unwrap_or("");
                    last_ok = !v.is_empty();
                }
                "goto" => {
                    let target = args.first().ok_or_else(|| IpxeError::Syntax {
                        line: line.line_no,
                        message: "goto requires a label".into(),
                    })?;
                    let target_pc = labels
                        .get(target)
                        .copied()
                        .ok_or_else(|| IpxeError::LabelNotFound(target.clone()))?;
                    pc = target_pc;
                    jumped = true;
                    break;
                }
                "echo" => {
                    echo_log.push(args.join(" "));
                    last_ok = true;
                }
                "sleep" | "prompt" | "dhcp" | "ifopen" => {
                    last_ok = true;
                }
                "nslookup" => {
                    // Without live DNS in pure evaluation, treat literal IPs as resolvable
                    // and hostnames as unresolved unless pre-populated.
                    if args.len() >= 2 {
                        let (dest, _) = split_typed_var(&args[0]);
                        let host = &args[1];
                        if host.parse::<std::net::IpAddr>().is_ok() {
                            vars.insert(dest.to_string(), host.clone());
                            last_ok = true;
                        } else {
                            last_ok = false;
                        }
                    } else {
                        last_ok = false;
                    }
                }
                "imgfree" => {
                    kernel_url = None;
                    kernel_args.clear();
                    initrd_urls.clear();
                    last_ok = true;
                }
                "kernel" => {
                    let mut i = 0;
                    while i < args.len() && args[i].starts_with("--") {
                        if args[i] == "--name" {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i >= args.len() {
                        return Err(IpxeError::Syntax {
                            line: line.line_no,
                            message: "kernel requires a URL".into(),
                        });
                    }
                    kernel_url = Some(args[i].clone());
                    kernel_args = args[i + 1..].to_vec();
                    last_ok = true;
                }
                "imgargs" => {
                    // `imgargs <image-name> <args...>` or `imgargs <args...>`
                    if args.len() >= 2 && !args[0].contains('=') {
                        kernel_args = args[1..].to_vec();
                    } else {
                        kernel_args = args.to_vec();
                    }
                    last_ok = true;
                }
                "initrd" => {
                    let mut i = 0;
                    while i < args.len() && args[i].starts_with("--") {
                        if args[i] == "--name" {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i >= args.len() {
                        return Err(IpxeError::Syntax {
                            line: line.line_no,
                            message: "initrd requires a URL".into(),
                        });
                    }
                    initrd_urls.push(args[i].clone());
                    last_ok = true;
                }
                "chain" => {
                    let mut autofree = false;
                    let mut url: Option<String> = None;
                    for a in args {
                        if a == "--autofree" || a == "--replace" {
                            autofree = true;
                        } else if !a.starts_with("--") && url.is_none() {
                            url = Some(a.clone());
                        }
                    }
                    let url = url.ok_or_else(|| IpxeError::Syntax {
                        line: line.line_no,
                        message: "chain requires a URL".into(),
                    })?;
                    return Ok(IpxeAction::Chain { url, autofree });
                }
                "boot" => {
                    let Some(kurl) = kernel_url else {
                        return Err(IpxeError::MissingKernel);
                    };
                    return Ok(IpxeAction::Boot(BootSpec {
                        kernel_url: kurl,
                        initrd_urls,
                        cmdline: kernel_args.join(" "),
                        echo_log,
                    }));
                }
                "exit" => {
                    return Ok(IpxeAction::Exit);
                }
                _ => {
                    // Unknown non-fatal iPXE command (e.g. console, colour, cpuid)
                    last_ok = false;
                }
            }
        }

        if !jumped {
            pc += 1;
        }
    }

    // If a script staged a kernel without an explicit trailing `boot`, treat
    // that as an error unless `exit` was called.
    if let Some(kurl) = kernel_url {
        return Ok(IpxeAction::Boot(BootSpec {
            kernel_url: kurl,
            initrd_urls,
            cmdline: kernel_args.join(" "),
            echo_log,
        }));
    }

    Ok(IpxeAction::Exit)
}

fn preprocess_lines(script: &str) -> Result<Vec<ScriptLine>, IpxeError> {
    let raw_lines: Vec<&str> = script.lines().collect();
    let first_non_empty = raw_lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if !first_non_empty.starts_with("#!ipxe") {
        return Err(IpxeError::MissingHeader);
    }

    let mut merged: Vec<ScriptLine> = Vec::new();
    let mut current = String::new();
    let mut start_line = 1usize;

    for (idx, raw) in raw_lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed_end = raw.trim_end_matches('\r');
        if current.is_empty() {
            start_line = line_no;
        }
        if let Some(without_slash) = trimmed_end.strip_suffix('\\') {
            current.push_str(without_slash);
            if !current.ends_with(' ') {
                current.push(' ');
            }
        } else {
            current.push_str(trimmed_end);
            merged.push(ScriptLine {
                line_no: start_line,
                text: std::mem::take(&mut current),
            });
        }
    }

    if !current.is_empty() {
        merged.push(ScriptLine {
            line_no: start_line,
            text: current,
        });
    }

    Ok(merged)
}

fn split_segments(line: &str, line_no: usize) -> Result<Vec<Segment>, IpxeError> {
    let mut segments = Vec::new();
    let mut cur_tokens: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut combinator = Combinator::Always;

    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut in_quotes = false;

    while i < chars.len() {
        let c = chars[i];
        if in_quotes {
            if c == '"' {
                in_quotes = false;
            } else {
                cur_tok.push(c);
            }
            i += 1;
            continue;
        }

        match c {
            '"' => {
                in_quotes = true;
                i += 1;
            }
            '#' if cur_tok.is_empty() => {
                // Start of inline comment
                break;
            }
            c if c.is_whitespace() => {
                if !cur_tok.is_empty() {
                    cur_tokens.push(std::mem::take(&mut cur_tok));
                }
                i += 1;
            }
            ';' => {
                if !cur_tok.is_empty() {
                    cur_tokens.push(std::mem::take(&mut cur_tok));
                }
                segments.push(Segment {
                    combinator,
                    tokens: std::mem::take(&mut cur_tokens),
                });
                combinator = Combinator::Always;
                i += 1;
            }
            '&' if i + 1 < chars.len() && chars[i + 1] == '&' => {
                if !cur_tok.is_empty() {
                    cur_tokens.push(std::mem::take(&mut cur_tok));
                }
                segments.push(Segment {
                    combinator,
                    tokens: std::mem::take(&mut cur_tokens),
                });
                combinator = Combinator::And;
                i += 2;
            }
            '|' if i + 1 < chars.len() && chars[i + 1] == '|' => {
                if !cur_tok.is_empty() {
                    cur_tokens.push(std::mem::take(&mut cur_tok));
                }
                segments.push(Segment {
                    combinator,
                    tokens: std::mem::take(&mut cur_tokens),
                });
                combinator = Combinator::Or;
                i += 2;
            }
            _ => {
                cur_tok.push(c);
                i += 1;
            }
        }
    }

    if in_quotes {
        return Err(IpxeError::Syntax {
            line: line_no,
            message: "unterminated double quote".into(),
        });
    }

    if !cur_tok.is_empty() {
        cur_tokens.push(cur_tok);
    }
    if !cur_tokens.is_empty() {
        segments.push(Segment {
            combinator,
            tokens: cur_tokens,
        });
    }

    Ok(segments)
}

fn split_typed_var(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once(':') {
        Some((name, ty)) => (name, Some(ty)),
        None => (raw, None),
    }
}

fn expand_vars(input: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            let (name, _) = split_typed_var(key);
            if let Some(val) = vars.get(name) {
                out.push_str(val);
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

impl fmt::Display for BootSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kernel={} initrds=[{}] cmdline={}",
            self.kernel_url,
            self.initrd_urls.join(", "),
            self.cmdline
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMEE_HOOK_SCRIPT: &str = r#"#!ipxe
# Try an IP literal first so it works even when nslookup is unavailable.
clear syslog-address
set syslog-address:ipv4 1.2.3.4 || nslookup syslog-address 1.2.3.4 && set syslog ${syslog-address} || echo [WARN] Failed to configure syslog host 1.2.3.4
clear syslog-address

echo Loading the Tinkerbell Hook iPXE script...

set arch x86_64
set download-url http://location:8080/to/kernel/and/initrd
set kernel vmlinuz-x86_64
set initrd initramfs-x86_64
set retries:int32 10
set retry_delay:int32 3

set idx:int32 0
:retry_kernel
kernel ${download-url}/${kernel} \
facility=onprem syslog_host=1.2.3.4 grpc_authority=1.2.3.4:42113 worker_id=3c:ec:ef:4c:4f:54 \
initrd=${initrd} console=tty0 console=ttyS0,115200 && goto download_initrd || iseq ${idx} ${retries} && goto kernel-error || inc idx && echo retry in ${retry_delay} seconds ; sleep ${retry_delay} ; goto retry_kernel

:download_initrd
set idx:int32 0
:retry_initrd
initrd ${download-url}/${initrd} && goto boot || iseq ${idx} ${retries} && goto initrd-error || inc idx && echo retry in ${retry_delay} seconds ; sleep ${retry_delay} ; goto retry_initrd

:boot
set idx:int32 0
:retry_boot
boot || iseq ${idx} ${retries} && goto boot-error || inc idx && echo retry in ${retry_delay} seconds ; sleep ${retry_delay} ; goto retry_boot

:kernel-error
echo Failed to load kernel
imgfree
exit
"#;

    #[test]
    fn evaluates_real_tinkerbell_smee_hook_script() {
        let action = evaluate(SMEE_HOOK_SCRIPT, &EvalContext::default()).expect("evaluate smee");
        match action {
            IpxeAction::Boot(spec) => {
                assert_eq!(
                    spec.kernel_url,
                    "http://location:8080/to/kernel/and/initrd/vmlinuz-x86_64"
                );
                assert_eq!(
                    spec.initrd_urls,
                    vec!["http://location:8080/to/kernel/and/initrd/initramfs-x86_64"]
                );
                assert!(spec.cmdline.contains("facility=onprem"));
                assert!(spec.cmdline.contains("initrd=initramfs-x86_64"));
                assert!(spec.cmdline.contains("console=ttyS0,115200"));
                assert_eq!(
                    spec.echo_log,
                    vec!["Loading the Tinkerbell Hook iPXE script..."]
                );
            }
            other => panic!("expected Boot, got {other:?}"),
        }
    }

    #[test]
    fn evaluates_chain_autofree_with_mac_interpolation() {
        let script = r#"#!ipxe
echo Chaining to per-node script
chain --autofree http://10.0.2.2:8080/${mac}/auto.ipxe
"#;
        let ctx = EvalContext::default().with_var("mac", "52:54:00:12:34:56");
        let action = evaluate(script, &ctx).expect("evaluate chain");
        assert_eq!(
            action,
            IpxeAction::Chain {
                url: "http://10.0.2.2:8080/52:54:00:12:34:56/auto.ipxe".to_string(),
                autofree: true,
            }
        );
    }

    #[test]
    fn evaluates_multi_initrd_and_talos_cmdline() {
        let script = r#"#!ipxe
set base http://10.0.2.2:8080/talos
kernel ${base}/vmlinuz-arm64 talos.platform=metal console=ttyAMA0,115200 init_on_alloc=1
initrd --name base ${base}/initramfs-arm64.xz
initrd --name overlay ${base}/overlay.cpio.gz
boot
"#;
        let action = evaluate(script, &EvalContext::default()).expect("evaluate talos");
        match action {
            IpxeAction::Boot(spec) => {
                assert_eq!(spec.kernel_url, "http://10.0.2.2:8080/talos/vmlinuz-arm64");
                assert_eq!(
                    spec.initrd_urls,
                    vec![
                        "http://10.0.2.2:8080/talos/initramfs-arm64.xz",
                        "http://10.0.2.2:8080/talos/overlay.cpio.gz",
                    ]
                );
                assert_eq!(
                    spec.cmdline,
                    "talos.platform=metal console=ttyAMA0,115200 init_on_alloc=1"
                );
            }
            other => panic!("expected Boot, got {other:?}"),
        }
    }

    #[test]
    fn rejects_script_without_ipxe_header() {
        let err = evaluate(
            "kernel http://example.com/vmlinuz\nboot\n",
            &EvalContext::default(),
        )
        .unwrap_err();
        assert!(matches!(err, IpxeError::MissingHeader));
    }

    #[test]
    fn handles_loop_counter_with_iseq_and_inc() {
        let script = r#"#!ipxe
set idx:int32 0
set limit:int32 2
:loop
iseq ${idx} ${limit} && goto done || inc idx ; goto loop
:done
kernel http://10.0.2.2:8080/vmlinuz count=${idx}
boot
"#;
        let action = evaluate(script, &EvalContext::default()).expect("evaluate loop");
        match action {
            IpxeAction::Boot(spec) => assert_eq!(spec.cmdline, "count=2"),
            other => panic!("expected Boot, got {other:?}"),
        }
    }
}
