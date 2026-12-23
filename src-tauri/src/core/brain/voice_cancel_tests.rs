use super::*;
use std::io::{BufRead, BufReader};

fn active() -> (Arc<BrainService>, VoiceTurn) {
    let (svc, _) = fixture("voice-stop", json!({"running_apps_enabled":false}));
    svc.voice_engine().simulate_listener();
    let turn = VoiceTurn::default();
    *svc.voice_turn.lock().unwrap() = Some(turn.clone());
    (svc, turn)
}

#[test]
fn stop_words_cancel_pending_approval_without_a_new_model_call() {
    let (svc, turn) = active();
    let approvals = svc.gate.approvals.clone();
    let waiter = std::thread::spawn(move || {
        turn.bind();
        approvals.wait_decision("voice-test", "voice-test", Duration::from_secs(4))
    });
    for _ in 0..100 {
        if !svc.gate.approvals.pending().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!svc.gate.approvals.pending().is_empty());
    svc.on_voice_utterance("停止。".into());
    let t = std::time::Instant::now();
    assert!(!waiter.join().unwrap());
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(svc.gate.approvals.pending().is_empty());
    assert!(svc.voice_engine().is_active());
    assert!(svc.voice_turn.lock().unwrap().is_none());
    assert!(!crate::core::stopped());
}

#[test]
fn exit_rejects_delayed_tool_call() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (svc, paths) = fixture(
        "voice-late",
        json!({
            "base_url":format!("http://{}",listener.local_addr().unwrap()),
            "running_apps_enabled":false
        }),
    );
    svc.voice_engine().simulate_listener();
    let file = paths.repo_root.join("late-response.txt");
    std::fs::write(&file, "test").unwrap();
    let turn = VoiceTurn::default();
    *svc.voice_turn.lock().unwrap() = Some(turn.clone());
    let task = svc.clone();
    let worker = std::thread::spawn(move || {
        turn.bind();
        task.ask(
            "voice",
            "请读取测试文件",
            true,
            Some(Arc::new(|_| panic!("stale speech"))),
            Some(&turn),
        )
    });
    listener.set_nonblocking(true).unwrap();
    let start = std::time::Instant::now();
    let mut sock = loop {
        if let Ok((s, _)) = listener.accept() {
            break s;
        }
        assert!(start.elapsed() < Duration::from_secs(6));
        std::thread::sleep(Duration::from_millis(10));
    };
    sock.set_nonblocking(false).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(&mut sock);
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
    let mut request = vec![0; size];
    reader.read_exact(&mut request).unwrap();
    let v: Value = serde_json::from_slice(&request).unwrap();
    assert_eq!(v["stream"], true);
    svc.voice_proxy(false, &json!({}));
    assert!(!svc.voice_engine().is_active());
    svc.on_voice_utterance("退出后迟到的识别结果".into());
    assert!(svc.voice_turn.lock().unwrap().is_none());
    let delta = json!({"role":"assistant","tool_calls":[{"index":0,"id":"ct1","type":"function","function":{"name":"read_file","arguments":json!({"path":file}).to_string()}}]});
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
    let body = format!("data: {}\n\ndata: [DONE]\n\n", data);
    write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    drop(sock);
    drop(listener);
    assert!(worker.join().unwrap().unwrap().is_empty());
    let audit = std::fs::read_to_string(paths.agent_dir.join("audit.log")).unwrap_or_default();
    assert!(!audit.contains("late-response.txt"));
    assert!(store::agent_messages(&paths).is_empty());
}

#[test]
fn progress_checks_keep_the_original_job_and_stop_still_cancels() {
    let (svc,turn)=active();
    let (tx,rx)=std::sync::mpsc::channel();
    *turn.1.lock().unwrap()=VoiceProgress{channel:Some(tx),message:"正在尝试打开。",checked:false};
    for (q,reply) in [("打开了吗？","正在尝试打开。"),("做到哪一步了？","正在尝试打开。"),("你好。","在呢。")] {
        svc.on_voice_utterance(q.into());
        assert_eq!(rx.try_recv().unwrap(),reply);
        assert!(!turn.stopped());
    }
    svc.on_voice_utterance("停止。".into());
    assert!(turn.stopped());
}

#[test]
fn voice_approval_requires_fresh_final_phrase_and_never_remembers() {
    for yes in [true,false] {
        let (svc,turn)=active();
        let reg=svc.gate.approvals.clone();
        reg.listen_for_voice(Arc::downgrade(&turn.0),Arc::new(||{}));
        let before=std::time::Instant::now();
        let waiter=std::thread::spawn(move || {
            turn.bind();
            reg.wait_decision_remember("权限测试","仅读测试",Duration::from_secs(5),true)
        });
        for _ in 0..100 {
            if !svc.gate.approvals.pending().is_empty() {break}
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(svc.gate.approvals.pending()[0].voice_once);
        std::thread::sleep(Duration::from_millis(550));
        svc.on_voice_segment("好。".into(),Some(std::time::Instant::now()));
        svc.on_voice_segment("允许这次。".into(),None);
        svc.on_voice_segment("允许这次。".into(),Some(before));
        assert_eq!(svc.gate.approvals.pending().len(),1);
        svc.on_voice_segment(if yes {"允许这次。"} else {"拒绝这次。"}.into(),Some(std::time::Instant::now()));
        assert_eq!(waiter.join().unwrap(),(yes,false));
        assert!(svc.gate.approvals.pending().is_empty());
    }
}
