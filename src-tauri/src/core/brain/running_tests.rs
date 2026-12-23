// Local model only. Do not print window titles or save them in test output.
#[test]
fn running_switch_and_denial() {
    let (svc, paths) = fixture("running-switch", json!({}));
    assert_eq!(svc.public_state()[running::KEY], true);
    let cfg = svc.cfg();
    let ctx = ToolContext { local:Default::default(),
        desktop:&svc.desktop,
        launches: Default::default(),
        reads: Default::default(),
        paths: &paths,
        cfg: &cfg,
        gate: &svc.gate,
        exec: &svc.exec,
        mcp: &svc.mcp,
        computer: None,
    };
    assert!(!tools::execute(&ctx, "list_running_apps", &json!({"extra":1})).ok);
    assert!(svc
        .update_settings(&json!({"running_apps_enabled":"no"}))
        .is_err());
    assert_eq!(
        svc.update_settings(&json!({"running_apps_enabled":false}))
            .unwrap()[running::KEY],
        false
    );
    assert!(!tools::tool_specs(&svc.cfg())
        .iter()
        .any(|s| s["name"] == "list_running_apps"));
    assert!(!tools::execute(&ctx, "list_running_apps", &json!({})).ok);
    let answer = svc
        .ask("switch", "我现在开着什么", false, None, None)
        .unwrap();
    assert!(answer.contains("感知已关闭"));
    assert_eq!(
        svc.update_settings(&json!({"running_apps_enabled":true}))
            .unwrap()[running::KEY],
        true
    );
}

#[cfg(windows)]
#[test]
#[ignore = "interactive desktop: open Notepad, Chrome and Weixin"]
fn running_live() {
    use std::time::Instant;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (svc, paths) = fixture(
        "running-live",
        json!({
            "base_url":format!("http://{}",listener.local_addr().unwrap()),
            "llm_budget_per_minute":200,"llm_budget_per_day":400
        }),
    );
    let server = std::thread::spawn(move || {
        use std::io::BufRead;
        for i in 0..43 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    size = n.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let req: Value = serde_json::from_slice(&bytes).unwrap();
            let sys = req["messages"][0]["content"].as_str().unwrap();
            let tools = req["tools"].as_array().unwrap();
            let live = tools
                .iter()
                .any(|t| t["function"]["name"] == "list_running_apps");
            let mut msg = json!({"role":"assistant","content":"ok"});
            if i == 42 {
                assert!(!live && !sys.contains("当前前台：") && sys.contains("实时应用感知已关闭"));
            } else if i % 2 == 0 {
                assert!(live && sys.contains("当前前台："));
                if i == 40 {
                    assert_eq!(tools.len(), 1);
                }
                msg = json!({"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"list_running_apps","arguments":"{}"}}]});
            } else {
                let last = req["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(last["role"], "tool");
                let result: Value =
                    serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                let snapshot: Value =
                    serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
                let apps = snapshot["apps"].as_array().unwrap();
                for name in ["记事本", "Chrome", "微信"] {
                    assert!(apps.iter().any(|a| a["name"] == name), "missing {name}");
                }
                let active: Vec<_> = apps.iter().filter(|a| a["foreground"] == true).collect();
                assert_eq!(active.len(), 1);
                let name = active[0]["name"].as_str().unwrap();
                let w = active[0]["windows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|w| w["foreground"] == true)
                    .unwrap();
                assert!(!w["title"].as_str().unwrap().is_empty());
                msg["content"] = json!(format!(
                    "记事本、Chrome、微信等共{}个应用，前台{}",
                    apps.len(),
                    name
                ));
            }
            let body=json!({"choices":[{"message":msg,"finish_reason":if msg.get("tool_calls").is_some(){"tool_calls"}else{"stop"}}]}).to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
    });
    let mut durations = vec![];
    for i in 0..21 {
        let start = Instant::now();
        let answer = svc
            .ask(
                "live",
                if i == 20 {
                    "把前台这个关掉"
                } else {
                    "我现在开着什么"
                },
                false,
                None,
                None,
            )
            .unwrap();
        let ms = start.elapsed().as_millis();
        if i < 20 {
            durations.push(ms);
        }
        if i == 0 || i >= 19 {
            println!("turn={} ms={} {}", i + 1, ms, answer);
        }
    }
    svc.update_settings(&json!({"running_apps_enabled":false}))
        .unwrap();
    assert!(svc
        .ask("live", "我现在开着什么", false, None, None)
        .unwrap()
        .contains("感知已关闭"));
    svc.ask("live", "你好", false, None, None).unwrap();
    server.join().unwrap();
    durations.sort();
    println!(
        "20 turns median_ms={} max_ms={} disabled=no summary or tool",
        durations[10], durations[19]
    );
    let log = std::fs::read_to_string(paths.agent_dir.join("audit.log")).unwrap();
    let calls: Vec<_> = log
        .lines()
        .filter(|l| l.contains("list_running_apps"))
        .collect();
    assert_eq!(calls.len(), 21);
    assert!(!log.contains("run_command") && !log.contains("screenshot"));
    println!("audit count={} {}", calls.len(), calls[0]);
    svc.update_settings(&json!({"running_apps_enabled":true}))
        .unwrap();
    assert!(svc.public_state()[running::KEY].as_bool().unwrap());
}

#[cfg(windows)]
#[test]
#[ignore = "interactive desktop: switch between Notepad, Chrome and Weixin"]
fn running_focus_switch() {
    use crate::core::activity::win;
    use std::time::Instant;
    let (svc, _) = fixture("focus-switch", json!({}));
    let mut seen = std::collections::HashSet::new();
    let mut last = 0;
    println!("Switch focus now");
    for _ in 0..600 {
        let front = unsafe { win::GetForegroundWindow() };
        if !front.is_null() && front as usize != last {
            let mut pid = 0;
            unsafe {
                win::GetWindowThreadProcessId(front, &mut pid);
            }
            let started = Instant::now();
            let shot = running::snapshot();
            let us = started.elapsed().as_micros();
            let summary = svc.running.summary().unwrap_or_default();
            if front != unsafe { win::GetForegroundWindow() } {
                continue;
            }
            if let Some(a) = shot.apps.iter().find(|a| a.foreground) {
                assert!(a.windows.iter().any(|w| w.foreground && w.pid == pid));
                assert!(summary.starts_with(&format!("当前前台：\"{}\"", a.name)));
                println!(
                    "focus={} pid={} elapsed_us={} summary_match=true",
                    a.name, pid, us
                );
                if ["记事本", "微信", "Chrome"].contains(&a.name.as_str()) {
                    seen.insert(a.name.clone());
                }
                if seen.len() == 3 {
                    break;
                }
            }
            last = front as usize;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(seen.len(), 3, "need all three real foreground apps");
}
