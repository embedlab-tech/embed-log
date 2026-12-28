//! S09: end to end, the desk workflow of design section 6 with the real binary. Two pty boards, two
//! stations on virtual ports, provisioning-like traffic, `embed-log route switch LINK`, link traffic,
//! decoded sniff lines, markers, export.
#![cfg(unix)]

mod acceptance_support;

use acceptance_support::*;
use serde_json::Value;

#[test]
fn desk_workflow_station_then_link() {
    let (mut rdr, mut ctrl) = (Device::new(), Device::new());
    let dir = temp_dir("s09-desk");
    let server = Server::start("s09-desk", &desk_config(&rdr, &ctrl, &dir));

    // 1. Provisioning: one station per board, each talks only to its board.
    let mut st_rdr = Client::open(&dir.join("rdr-com"));
    let mut st_ctrl = Client::open(&dir.join("ctrl-com"));
    let prov_ctrl = coap_get_core(0x0101);
    st_ctrl.send(&prov_ctrl);
    assert_eq!(ctrl.recv(prov_ctrl.len(), T), prov_ctrl);
    let prov_rdr = coap_get_core(0x0202);
    st_rdr.send(&prov_rdr);
    assert_eq!(rdr.recv(prov_rdr.len(), T), prov_rdr);
    let ack = coap_get_core(0x0303);
    ctrl.send(&ack);
    assert_eq!(st_ctrl.recv(ack.len(), T), ack);
    assert!(
        st_rdr.drain(QUIET).is_empty(),
        "no cross-talk between stations"
    );

    // 2. After the install trigger: link the boards, no process stops.
    let out = server.cli(&["route", "switch", "LINK", "--json"]);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let routes = &v["serial"]["routes"];
    assert_eq!(find(routes, "LINK")["enabled"], true, "{v}");
    assert_eq!(find(routes, "RDR")["enabled"], false);
    assert_eq!(find(routes, "CTRL")["enabled"], false);

    // 3. The boards talk to each other (uart-link sync).
    let sync = coap_get_core(0x0404);
    rdr.send(&sync);
    assert_eq!(ctrl.recv(sync.len(), T), sync);
    let sync_reply = coap_get_core(0x0505);
    ctrl.send(&sync_reply);
    assert_eq!(rdr.recv(sync_reply.len(), T), sync_reply);
    assert!(
        st_ctrl.drain(QUIET).is_empty() && st_rdr.drain(QUIET).is_empty(),
        "stations hear nothing now"
    );

    // A station that is still connected cannot disturb the link.
    st_ctrl.send(b"\xc0late\xc0");
    assert!(ctrl.drain(QUIET).is_empty());

    // 4. The session tells the whole story.
    let has = |source: &str, id: &str| {
        server
            .messages_of(source)
            .iter()
            .any(|m| m.contains(id) && m.contains("c:GET"))
    };
    assert!(
        eventually(T, || {
            has("CTRL_COM.tx", "0101")
                && has("RDR_COM.tx", "0202")
                && has("CTRL_COM.rx", "0303")
                && has("RDR_COM.rx", "0404")
                && has("CTRL_COM.tx", "0404")
                && has("CTRL_COM.rx", "0505")
                && has("RDR_COM.tx", "0505")
        }),
        "CTRL_COM.tx {:?}\nCTRL_COM.rx {:?}\nRDR_COM.tx {:?}\nRDR_COM.rx {:?}",
        server.messages_of("CTRL_COM.tx"),
        server.messages_of("CTRL_COM.rx"),
        server.messages_of("RDR_COM.tx"),
        server.messages_of("RDR_COM.rx")
    );
    assert!(
        server
            .marker_labels()
            .iter()
            .any(|l| l.contains("route LINK switch")),
        "{:?}",
        server.marker_labels()
    );

    // The switch happened between the provisioning frames and the link frames in session order.
    let records = server.records();
    let seq_of = |pred: &dyn Fn(&Value) -> bool| -> u64 {
        records
            .iter()
            .find(|r| pred(r))
            .and_then(|r| r["sequence"].as_u64())
            .expect("record")
    };
    let prov = seq_of(&|r| {
        r["source_id"] == "CTRL_COM.rx" && r["message"].as_str().unwrap_or("").contains("0303")
    });
    let link = seq_of(&|r| {
        r["source_id"] == "CTRL_COM.tx" && r["message"].as_str().unwrap_or("").contains("0404")
    });
    assert!(
        prov < link,
        "provisioning reply ({prov}) before link traffic ({link})"
    );

    // 5. Counters agree with what happened.
    let st = server.cli(&["serial", "status", "--json"]);
    let st: Value = serde_json::from_slice(&st.stdout).unwrap();
    let ep = &st["serial"]["endpoints"];
    assert!(
        find(ep, "CTRL_STATION")["dropped_unrouted"]
            .as_u64()
            .unwrap()
            >= 6,
        "{st}"
    );
    assert_eq!(find(ep, "CTRL_COM")["write_errors"], 0);
    let link_route = find(&st["serial"]["routes"], "LINK");
    assert_eq!(
        link_route["bytes_a_to_b"],
        sync.len() as u64,
        "{link_route}"
    );
    assert_eq!(link_route["bytes_b_to_a"], sync_reply.len() as u64);

    // 6. The exported session shows the sniff tabs.
    let export = server.cli(&["export", "--json"]);
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let html = std::fs::read_to_string(server.session_dir().join("session.html")).unwrap();
    assert!(
        html.contains("CTRL_COM.rx") && html.contains("RDR_COM.tx"),
        "session.html lists the sniff sources"
    );

    let out = server.stop();
    assert!(
        std::fs::symlink_metadata(dir.join("ctrl-com")).is_err(),
        "{out}"
    );
}
