// Wayland capture via wl-paste --watch. Two watchers, since --type selects one
// representation each. XWayland mirrors X11 clipboard changes, so X11 apps are
// covered too
//
// TODO use a native ext-data-control client to see every offered MIME type,
// which is needed to honour password manager secret hints
use crate::proto::Res;
use std::{
    process::{Child, Command},
    thread::sleep,
    time::Duration,
};

fn spawn_all(exe: &std::path::Path) -> Res<Vec<Child>> {
    let mut kids = Vec::new();
    for ty in ["text", "image"] {
        let child = Command::new("wl-paste")
            .args(["--type", ty, "--watch"])
            .arg(exe)
            .args(["copy", "--source", "wayland"])
            .spawn();
        match child {
            Ok(c) => kids.push(c),
            Err(e) => {
                for k in kids.iter_mut() {
                    let _ = k.kill();
                    let _ = k.wait();
                }
                return Err(format!("cannot start wl-paste (is wl-clipboard installed?): {e}").into());
            }
        }
    }
    Ok(kids)
}

pub fn run() -> Res<u8> {
    let exe = std::env::current_exe()?;
    loop {
        let mut kids = spawn_all(&exe)?;
        'wait: loop {
            sleep(Duration::from_secs(1));
            for k in kids.iter_mut() {
                if let Ok(Some(status)) = k.try_wait() {
                    warn!("wl-paste exited ({status}); restarting watchers");
                    break 'wait;
                }
            }
        }
        for k in kids.iter_mut() {
            let _ = k.kill();
            let _ = k.wait();
        }
        sleep(Duration::from_secs(2));
    }
}
