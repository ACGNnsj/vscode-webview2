#[path = "../src/management.rs"]
mod management;

#[test]
fn reads_request_header_and_encodes_single_layer_reply() {
    let mut call = vec![4, 4, 6, 100, 6, 7, 1, 10];
    call.extend(b"extensions");
    call.extend([1, 12]);
    call.extend(b"getInstalled");
    call.extend([4, 0]);
    assert_eq!(
        management::request(&call).unwrap(),
        (7, "extensions", "getInstalled")
    );
    assert!(management::request(&call[..18]).is_err());
    assert_eq!(
        management::response(7, Some(&serde_json::json!({"ready":true}))).unwrap(),
        b"\x04\x02\x06\xc9\x01\x06\x07\x05\x0e{\"ready\":true}"
    );
    assert_eq!(
        management::response(7, None).unwrap(),
        [4, 2, 6, 201, 1, 6, 7, 0]
    );
}
