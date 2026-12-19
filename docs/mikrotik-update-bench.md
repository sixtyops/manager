# RouterOS update bench

Keep physical and scheduled updates closed. Prove one manual hop on a disposable ARM64 CHR through the shared firmware executor. The operator must be able to discard the guest and recreate its original disk. No customer traffic, physical ports or production credentials belong on this guest.

1. Check the explicit bench target, approved SSH pin, serial, CHR board, ARM64 architecture, installed package, starting version, free space and empty package stage. Compare two configuration reads. Encrypt the snapshot and verify it in the transaction that consumes the exact grant and reserves the site. Fail closed on incomplete evidence.
2. Require the normal approval, plan, window, manual hardware-backed grant and Global Stop checks. Commit staging intent before creating the package. Refuse overwrite. Compare the full SFTP readback with the approved digest.
3. Record activation intent. RouterOS installs the staged package on reboot. Activation rechecks the staged bytes. Record reboot intent and recheck authorization before sending one reboot request. An uncertain transfer or reboot never permits a second write.
4. Require two new authenticated reads of the target version, original identity and package state. Keep the attempt held on an unexpected result or missed deadline. A recovered virtual guest cannot prove powered port or traffic recovery.

The operator merges. This bench grants no authority to change the hEX S. Its first-add check captures the running configuration and the proposed account state separately. Require dedicated key login, verified local recovery, exact target approval and downstream forwarding evidence before enabling hardware updates.

## Manual scope

Build with the Cargo `bench` feature. Keep `MANAGER_ALLOW_DEV_BENCH_KEY` off.
The software bench key cannot arm manual attempts. Set
`SIXTYOPS_BENCH_DISPOSABLE_CHR` to the isolated guest's loopback SSH forward
(`127.0.0.1` and a port above 1024). Use an isolated Manager database with
a verified router inventory row for that address, an approved SSH pin,
a verified CHR system ID and a verified password credential.
Reserve the site and verify that the guest disk can be recreated.
Do not forward a physical router or a production VM.

The only accepted package is `routeros-7.21.5-arm64.npk` for an ARM64 CHR
on 7.20.8. Its size is 13,446,249 bytes. Its SHA-256 is
`0767922483a21753dd3208a878e3d307a3a94a38468eaeb317e54245cc0efc3b`.
The digest restricts the bench. The operator must approve the artifact separately.
Upload and approve it through the normal firmware API. Use the manual
`firmware_attempt:v1` digest and window for the hardware touch, then submit
the same device, digest and window to `POST /api/firmware/attempts`.
Check the recorded state even when the request returns HTTP 200.
Only `succeeded` with outcome `verified` passes.

The CHR bench requires a nonempty `/interface export terse`. Compare the
interface commands before transfer, before reboot and on two new sessions
after restart. CHR returned errors for hardware button menus during full
exports. The interface snapshot covers only this disposable guest's network
configuration. It cannot restore the router. Never use it for a physical device.
On a hold, preserve the evidence and inspect the staged package before any
further action. An outstanding package can install on the next reboot.

## Reproduce the simulated attempt

Use Python 3.12 or later with the repository requirements and AsyncSSH 2.24.
Provide the exact package above. Run the following from the repository root
with a bench build of Manager. The fixture starts its own loopback servers,
temporary database and test credential authority. It accepts no external
device address. It never contacts the physical hEX S.

```sh
python -m acceptance.firmware.chr_bench /path/to/sixtyops-manager /path/to/routeros-7.21.5-arm64.npk
```

The simulator checks the hardware-model refusal, missing grant, wrong window,
corrupt package, stop, changed pin, recovery drift and successful update.
It cannot prove a real hardware touch or native RouterOS installation.
