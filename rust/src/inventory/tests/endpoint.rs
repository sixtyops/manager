use super::*;

fn ssh(ip: IpAddr) -> probe::Endpoint {
    probe::Endpoint {
        ip,
        pin_transport: Transport::Ssh,
        port: 22,
    }
}

#[tokio::test]
async fn inline_ssh_trust_matches_address_port_and_vendor_then_clears_on_edit() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, _, _) = inventory(&root).await;
    let admin = InventoryActor::admin_for_test();
    let create = || {
        let mut input = minimal_device([192, 0, 2, 86]);
        input.approved_fingerprint = Some("cd".repeat(32));
        input.approved_endpoint = Some(ssh(input.ip));
        input
    };
    let mut moved = create();
    moved.ip = [192, 0, 2, 87].into();
    let mut other = create();
    other.vendor = Some("tachyon".into());
    let mut wrong_port = create();
    wrong_port.approved_endpoint.as_mut().unwrap().port = 443;
    let mut missing = create();
    missing.approved_fingerprint = None;
    for input in [moved, other, wrong_port, missing] {
        assert!(matches!(
            inventory
                .change(&admin, Change::SaveDevice(None, input))
                .await,
            Err(InventoryError::Input)
        ));
    }
    let id = inventory
        .change(&admin, Change::SaveDevice(None, create()))
        .await
        .unwrap();
    let topology = inventory.topology().await.unwrap();
    let row = &topology.devices[&id];
    assert_eq!(row.pin_transport, Transport::Ssh);
    assert!(row.pinned);
    assert_eq!(row.role, Role::Router);

    inventory
        .change(
            &admin,
            Change::SaveDevice(Some(id), minimal_device([192, 0, 2, 87])),
        )
        .await
        .unwrap();
    let topology = inventory.topology().await.unwrap();
    let row = &topology.devices[&id];
    assert_eq!(row.pin_transport, Transport::Tls);
    assert!(!row.pinned);
    assert!(row.pending_fingerprint.is_none());
}

#[tokio::test]
async fn pending_ssh_trust_rejects_legacy_tls_wrong_address_and_port() {
    let root = tempfile::tempdir().unwrap();
    let (inventory, actor, _) = inventory(&root).await;
    let input = minimal_device([192, 0, 2, 91]);
    let endpoint = ssh(input.ip);
    let id = inventory
        .change(&actor, Change::SaveDevice(None, input))
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET pin_transport = 'ssh', role = 'router', pending_fingerprint = zeroblob(32) WHERE id = ?")
        .bind(id)
        .execute(&inventory.store.database)
        .await.unwrap();
    let admin = Admin::for_test();
    for wrong in [
        None,
        Some(probe::Endpoint {
            pin_transport: Transport::Tls,
            port: 443,
            ..endpoint
        }),
        Some(ssh([192, 0, 2, 92].into())),
        Some(probe::Endpoint {
            port: 443,
            ..endpoint
        }),
    ] {
        assert!(
            inventory
                .approve_poll_pin(&admin, id, &[0; 32], wrong)
                .await
                .is_err()
        );
    }
    inventory
        .approve_poll_pin(&admin, id, &[0; 32], Some(endpoint))
        .await
        .unwrap();
    let rows = inventory.devices("router", None, 1, 0).await.unwrap();
    assert!(rows[0].pinned);
    assert_eq!(rows[0].pin_transport, Transport::Ssh);
}
