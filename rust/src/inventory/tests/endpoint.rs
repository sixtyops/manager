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

#[tokio::test]
async fn moved_chr_preserves_ssh_and_serial_but_requires_new_endpoint_approval() {
    use crate::read_contract::{Credential, ReadOutcome, Target};
    use std::sync::atomic::Ordering;
    use tokio::time::{Duration, Instant};

    let root = tempfile::tempdir().unwrap();
    let (inventory, _, _) = inventory(&root).await;
    let actor = InventoryActor::admin_for_test();
    let mut input = minimal_device([127, 0, 0, 2]);
    let old_endpoint = ssh(input.ip);
    input.vendor = Some("mikrotik".into());
    input.model = Some("CHR".into());
    input.approved_fingerprint = Some("cd".repeat(32));
    input.approved_endpoint = Some(old_endpoint);
    let id = inventory
        .change(&actor, Change::SaveDevice(None, input))
        .await
        .unwrap();
    sqlx::query("UPDATE devices SET verified_serial = 'chr:FixtureSSH' WHERE id = ?")
        .bind(id)
        .execute(&inventory.store.database)
        .await
        .unwrap();

    let mut moved = minimal_device([127, 0, 0, 1]);
    moved.username = None;
    moved.password = None;
    let endpoint = ssh(moved.ip);
    inventory
        .change(&actor, Change::SaveDevice(Some(id), moved))
        .await
        .unwrap();
    let device = inventory.poll_device(id, 1).await.unwrap().unwrap();
    assert_eq!(device.pin_transport, Transport::Ssh);
    assert_eq!(device.verified_serial.as_deref(), Some("chr:FixtureSSH"));
    assert!(device.pinned_fingerprint.is_none());
    let fake = crate::ssh::tests::Fake::routeros();
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    let expected = device.expected();
    let target = |approved_pin| Target {
        address,
        approved_pin,
        expected: &expected,
        deadline: Instant::now() + Duration::from_secs(5),
    };
    let fixture = Credential {
        username: "",
        password: "",
    };
    assert!(matches!(
        crate::mikrotik::poll(device.pin_transport, target(None), &fixture).await,
        Ok(ReadOutcome::TrustPending(found)) if found == pin
    ));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
    sqlx::query("UPDATE devices SET pending_fingerprint = ? WHERE id = ?")
        .bind(pin.as_slice())
        .bind(id)
        .execute(&inventory.store.database)
        .await
        .unwrap();
    let admin = Admin::for_test();
    assert!(
        inventory
            .approve_poll_pin(&admin, id, &pin, Some(old_endpoint))
            .await
            .is_err()
    );
    inventory
        .approve_poll_pin(&admin, id, &pin, Some(endpoint))
        .await
        .unwrap();
    let approved = inventory.poll_device(id, 2).await.unwrap().unwrap();
    assert_eq!(approved.pinned_fingerprint.as_deref(), Some(pin.as_slice()));
    assert!(matches!(
        crate::mikrotik::poll(approved.pin_transport, target(Some(pin)), &fixture).await,
        Ok(ReadOutcome::Verified { identity, .. }) if identity.serial == "chr:FixtureSSH"
    ));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);
}
