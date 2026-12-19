//! TempPg: a private Postgres on a unix socket only.

use aswap_testkit::TempPg;

#[test]
fn unix_socket_only_postgres() {
    let Some(pg) = TempPg::start_or_skip("unix_socket_only_postgres") else {
        return;
    };
    assert_eq!(pg.psql("select 1 + 1").unwrap(), "2");
    // No TCP listener at all.
    assert_eq!(pg.psql("show listen_addresses").unwrap(), "");
    let socket = pg.socket_dir().join(format!(".s.PGSQL.{}", pg.port()));
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket_like()
    );
    assert!(
        pg.conninfo()
            .contains(&format!("host={}", pg.socket_dir().display()))
    );
    pg.psql("create table t (id int primary key); insert into t values (1), (2)")
        .unwrap();
    assert_eq!(pg.psql("select count(*) from t").unwrap(), "2");

    let pid = pg.pid() as libc::pid_t;
    let dir = pg.socket_dir();
    drop(pg);
    // SAFETY: probing with signal 0 only checks existence.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "postmaster stopped on drop");
    assert!(!dir.exists(), "directory removed on drop");
}

trait SocketLike {
    fn is_socket_like(&self) -> bool;
}

impl SocketLike for std::fs::FileType {
    fn is_socket_like(&self) -> bool {
        std::os::unix::fs::FileTypeExt::is_socket(self)
    }
}

#[test]
fn shared_postgres_outlives_the_thread_that_started_it() {
    // Shared the documented way: taken out and dropped at the end, so the
    // temporary directory does not leak.
    static SHARED: std::sync::Mutex<Option<TempPg>> = std::sync::Mutex::new(None);
    // Started on a short-lived thread, as the first test to touch a shared
    // TempPg would do. PDEATHSIG is tied to TempPg's own keeper thread, so
    // the server survives this thread's exit.
    std::thread::spawn(|| {
        *SHARED.lock().unwrap() = TempPg::start_or_skip("shared_postgres_outlives_the_thread");
    })
    .join()
    .unwrap();
    // A fresh thread ending must not matter either.
    std::thread::spawn(|| {}).join().unwrap();
    let Some(pg) = SHARED.lock().unwrap().take() else {
        return;
    };
    assert_eq!(pg.psql("select 40 + 2").unwrap(), "42");
    let pid = pg.pid() as libc::pid_t;
    // SAFETY: probing with signal 0 only checks existence.
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    let dir = pg.socket_dir();
    drop(pg);
    assert!(!dir.exists(), "directory removed once taken and dropped");
    // SAFETY: as above.
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
}
