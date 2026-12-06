use super::*;

#[test]
fn parses_partial_measurements_and_distinguishes_zero_from_unavailable() {
    let stats = parse(b"login banner\nos=Linux\ncpu=0\nram=950 1024\nuptime=9999\n").unwrap();
    assert_eq!(stats.cpu, Some(0));
    assert_eq!(stats.ram, Some((950, 1024)));
    assert_eq!(stats.uptime, Some(9999));
    let partial = parse(b"os=Windows\r\ncpu=101\r\nram=2048 1024\r\n").unwrap();
    assert_eq!(partial.os, "Windows");
    assert_eq!(partial.cpu, None);
    assert_eq!(partial.ram, None);
    assert!(parse(b"shell access disabled").is_none());
}
