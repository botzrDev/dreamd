use std::net::SocketAddr;

pub fn addr() -> SocketAddr {
    // The dev server port.
    SocketAddr::from(([127, 0, 0, 1], 8081))
}
