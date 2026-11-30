//! What `connect_timeout` does against addresses that answer, refuse, or say
//! nothing. The first argument is the connect timeout in seconds; each
//! later one is a target, `label,ip,scope,port`, where scope is an
//! interface index, 0 for none.
use std::net::{IpAddr, SocketAddr, SocketAddrV6, TcpStream};
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let timeout = Duration::from_secs(args.next().unwrap().parse().unwrap());
    for a in args {
        let p: Vec<&str> = a.split(',').collect();
        let port: u16 = p[3].parse().unwrap();
        let addr = match p[1].parse::<IpAddr>().unwrap() {
            IpAddr::V6(ip) => SocketAddr::V6(SocketAddrV6::new(ip, port, 0, p[2].parse().unwrap())),
            ip => SocketAddr::new(ip, port),
        };
        let t = Instant::now();
        let r = TcpStream::connect_timeout(&addr, timeout);
        let how = match r {
            Ok(_) => "connected".to_owned(),
            Err(e) => format!("{:?} os={:?} {e}", e.kind(), e.raw_os_error()),
        };
        println!("t={:>2}s {:<34} {:>9.3} ms  {how}", timeout.as_secs(), p[0], t.elapsed().as_secs_f64() * 1000.0);
    }
}
