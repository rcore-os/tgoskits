//! Mint credentials only on the user's browser host connection, never in chat.
use std::{env, path::Path};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Shell {
    Bash,
    Zsh,
    Powershell,
}

pub(crate) fn connect(
    root: &Path,
    id: Uuid,
    port: u16,
    shell: Shell,
    host: Option<&str>,
) -> Result<Value> {
    let remote = format!(
        "cd {} && {} studio ticket --workspace {id} --port {port}",
        quote_path(root)?,
        quote_path(&env::current_exe()?)?
    );
    if let Some(h) = host {
        ensure!(
            !h.is_empty()
                && !h.starts_with('-')
                && h.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"@_.-:[]".contains(&c)),
            "请提供有效的 SSH 目标"
        );
    }
    let command = match shell {
        Shell::Powershell => powershell(
            &remote,
            id,
            port,
            host.context("Windows 需要 Linux 工作区的 SSH 目标")?,
        ),
        Shell::Bash | Shell::Zsh => {
            let open = if matches!(shell, Shell::Zsh) {
                "open"
            } else {
                "xdg-open"
            };
            match host {
                Some(host) => forward(&remote, id, port, host, open),
                None => format!(
                    r#"(set -eu; u=$({remote} --browser 127.0.0.1:{port}); [ "$(curl --noproxy '*' -fsS http://127.0.0.1:{port}/identity)" = '{id}' ]; {open} "$u")"#
                ),
            }
        }
    };
    let line = command.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    Ok(json!({"command":line,"workspace":id,"port":port}))
}

fn forward(remote: &str, id: Uuid, port: u16, host: &str, open: &str) -> String {
    let ticket = quote(&format!("{remote} --browser 127.0.0.1:"));
    format!(
        r#"(set -eu; p=$((20000 + RANDOM % 30000));
        u=$(ssh -T -o BatchMode=yes {host} {ticket}"$p");
        case "$u" in "http://127.0.0.1:$p/#pair="*) ;; *) exit 1 ;; esac;
        ssh -NT -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=30
        -L "127.0.0.1:$p:127.0.0.1:{port}" {host} & t=$!;
        trap 'kill "$t" 2>/dev/null || :' EXIT; i=0;
        until [ "$(curl --noproxy '*' -fs --max-time 2 "http://127.0.0.1:$p/identity")" = '{id}' ]; do
        kill -0 "$t" && [ "$i" -lt 60 ] || exit 1; i=$((i+1)); sleep .15; done;
        {open} "$u"; wait "$t")"#
    )
}

fn powershell(remote: &str, id: Uuid, port: u16, host: &str) -> String {
    let remote = remote.replace('\'', "''");
    format!(
        r#"& {{ $ErrorActionPreference='Stop';
        $l=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0);
        $l.Start();$p=$l.LocalEndpoint.Port;$l.Stop();
        $u=ssh -T -o BatchMode=yes '{host}' ('{remote} --browser 127.0.0.1:'+$p);
        if($LASTEXITCODE -or $u -notmatch "^http://127\.0\.0\.1:$p/#pair=[a-f0-9]{{64}}$"){{throw 'Studio pairing failed'}};
        $s=Start-Process ssh -PassThru -NoNewWindow -ArgumentList @('-NT','-o','BatchMode=yes','-o','ExitOnForwardFailure=yes','-L',("127.0.0.1:"+$p+":127.0.0.1:{port}"),'{host}');
        try{{$ok=$false;for($i=0;$i -lt 50 -and !$s.HasExited;$i++){{
        try{{$ok=((Invoke-RestMethod "http://127.0.0.1:$p/identity" -TimeoutSec 2) -eq '{id}');break}}
        catch{{Start-Sleep -Milliseconds 150}} }};
        if(!$ok -or $s.HasExited){{throw 'SSH forwarding failed'}};
        Start-Process $u;Wait-Process -Id $s.Id}}finally{{if(!$s.HasExited){{$s.Kill()}}}} }}"#
    )
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn quote_path(path: &Path) -> Result<String> {
    let s = path.to_str().context("路径需要 UTF-8")?;
    ensure!(!s.contains(['\n', '\r']), "路径不能包含换行");
    Ok(quote(s))
}
