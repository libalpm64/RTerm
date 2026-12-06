use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[test]
fn socks5_client_authenticates_and_forwards_stream() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            // RFC 1929 auth
            let mut auth_head = [0u8; 2];
            sock.read_exact(&mut auth_head).await.unwrap();
            assert_eq!(auth_head[0], 0x01);
            let mut user = vec![0u8; auth_head[1] as usize];
            sock.read_exact(&mut user).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"alice");
            assert_eq!(pass, b"secret");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            // CONNECT request for domain "ssh.internal:2222"
            let mut req_head = [0u8; 5];
            sock.read_exact(&mut req_head).await.unwrap();
            assert_eq!(&req_head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut domain = vec![0u8; req_head[4] as usize];
            sock.read_exact(&mut domain).await.unwrap();
            assert_eq!(domain, b"ssh.internal");
            let mut port = [0u8; 2];
            sock.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 2222);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();

            // Echo tunneled payload
            let mut payload = [0u8; 4];
            sock.read_exact(&mut payload).await.unwrap();
            sock.write_all(&payload).await.unwrap();
        });

        let proxy = ProxyEndpoint {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("alice".into()),
            password: Some("secret".into()),
        };
        let mut stream = connect_stream(&proxy, "ssh.internal", 2222).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        server.await.unwrap();
    });
}

#[test]
fn http_connect_client_sends_basic_auth_and_parses_200() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req.push(b[0]);
            }
            let text = String::from_utf8(req).unwrap();
            assert!(text.starts_with("CONNECT target.local:22 HTTP/1.1\r\n"));
            assert!(text.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nOK")
                .await
                .unwrap();
        });

        let proxy = ProxyEndpoint {
            kind: ProxyKind::Http,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("user".into()),
            password: Some("pass".into()),
        };
        let mut stream = connect_stream(&proxy, "target.local", 22).await.unwrap();
        let mut buf = [0u8; 2];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"OK");
        server.await.unwrap();
    });
}
