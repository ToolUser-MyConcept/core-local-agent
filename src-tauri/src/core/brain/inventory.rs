// The installed Windows Python has sqlite3. Isolated mode ignores PYTHONPATH
// and user site packages. The worker code is embedded in the signed-off build.
use super::{apps, store::Paths};
use std::{process::Command, time::Duration};

fn worker(paths:&Paths, mode:&str) -> Command {
    let python=paths.home.join(r"AppData\Local\Programs\Python\Python314\python.exe");
    let mut cmd=Command::new(python);
    cmd.args(["-I","-B","-c",include_str!("inventory.py"),mode]).arg(&paths.agent_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

pub fn start(paths:Paths) {
    #[cfg(windows)]
    std::thread::spawn(move || {
        let cache=paths.clone();
        std::thread::spawn(move || loop {
            apps::inventory(&cache,true);
            std::thread::sleep(Duration::from_secs(120));
        });
        loop {
            let result=worker(&paths,"run").arg(&paths.memory_dir)
                .arg(std::process::id().to_string()).output();
            let error=match result {
                Ok(out)=>String::from_utf8_lossy(&out.stderr).into_owned(),
                Err(e)=>e.to_string(),
            };
            let _=std::fs::write(paths.agent_dir.join("inventory-error.log"),error);
            std::thread::sleep(Duration::from_secs(30));
        }
    });
}

pub fn query(paths:&Paths,scope:&str,term:&str,kind:&str)->String {
    if !matches!(scope,"apps"|"changes"|"tools"|"folders") {
        return "请选择 apps、changes、tools 或 folders。".into();
    }
    match worker(paths,"query").args([scope,term,kind]).output() {
        Ok(out) if out.status.success()=>String::from_utf8_lossy(&out.stdout).into_owned(),
        _=>"暂时读不到本机索引，请稍后再查。".into(),
    }
}
