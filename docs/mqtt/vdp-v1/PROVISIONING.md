# Protected VDP connection through Mosquitto

A dedicated MQTT listener uses mutual TLS (mTLS). Vynkor and the devices check the
broker's certificate and its DNS name. The broker checks the client certificate and
assigns rights by its CN. Set aside a separate CA for issuing client certificates and
give its public certificate to the broker. The broker's certificate is signed by a
server CA that the devices and Vynkor trust. The private keys of the CAs stay in the
system that issues certificates.
[Mosquitto options](https://mosquitto.org/man/mosquitto-conf-5.html#listeners)

## Issuing keys and setting up the broker

1. Assign the device a stable VDP ID. Create unique keys and CSRs for the device and
   the controller. The script saves the private key to a file with mode `0600` and
   prints the path of the CSR. Create the key on the client's side or carry it over a
   trusted local channel.

   ```sh
   python3 scripts/vdp-provision.py csr \
     --device-id desk-esp32 --generation 1 --output ./vdp-keys
   python3 scripts/vdp-provision.py csr --generation 1 --output ./vdp-keys
   ```

2. Sign the CSRs with the client CA for the `clientAuth` purpose. The CN is
   `vdp-device.desk-esp32.1` for the device and `vdp-controller.1` for the
   controller. Store the client certificates and their keys separately. The broker's
   certificate must have `serverAuth` and a SAN with the name the clients use.
3. Write the permitted certificate generations to the inventory. The number is the
   part of the CN that changes on rotation.

   ```json
   {"controller":1,"devices":{"desk-esp32":1}}
   ```

4. Generate the configuration of a separate broker or a separate Mosquitto instance.
   Pass the address of an interface the devices can reach. By default the listener is
   bound to `127.0.0.1`. The Mosquitto service user needs read access to the
   configuration, the ACL, the certificates and the server key.

   ```sh
   python3 scripts/vdp-provision.py render --inventory ./inventory.json \
     --output ./vdp-broker --bind 192.168.1.10 --port 8883 \
     --server-cert /path/server.pem --server-key /path/server.key.pem \
     --client-ca /path/client-ca.pem --crl /path/client-crl.pem
   mosquitto -c ./vdp-broker/mosquitto.conf
   ```

   `--crl` takes the current PEM CRL of the client CA. The generator writes separate
   configuration and ACL files; starting the broker and applying them is left to the
   operator. Each device reads only its own `command` and publishes only its own
   `capabilities`, `status`, `response` and `telemetry`. The controller reads these
   four topics and writes commands. The broker ties the MQTT Client ID to the
   authenticated identity.

## Connecting the clients

For Vynkor set `MQTT_PLUGIN_BROKER_HOST` and `MQTT_PLUGIN_BROKER_PORT=8883`. The
broker's name must match the SAN. Set `MQTT_PLUGIN_TLS=true`,
`MQTT_PLUGIN_CA_CERT_PATH` for the server CA, and `MQTT_PLUGIN_CLIENT_CERT_PATH` and
`MQTT_PLUGIN_CLIENT_KEY_PATH` for the controller's certificate and key. For devices
use the [MicroPython SDK](../../../sdk/micropython/README.md). Before TLS, synchronize
the board's clock from a trusted source.

To run the check with the controller's certificate, pass `--ca-file`, `--client-cert`
and `--client-key` to the compatibility script before the `firmware` subcommand. For
the time of such a run stop the ordinary instance of the MQTT plugin that uses the
same controller identity. A separate test environment lets the working controller stay
connected.

## Rotating and retiring a device

- To rotate, issue a new key and a CSR with a higher `--generation`. Sign the
  certificate, prepare it on the device, update the generation in the inventory and
  apply the new ACL. After the switch the old CN loses its rights to the topics. If a
  certificate is compromised, revoke it in the CA, update the CRL and restart the
  listener with the current files to end the earlier connections.
- When a device is retired in the normal way, it may publish an empty retained
  description and `online: false` before it disconnects. Then remove the device from
  the inventory and apply the configuration with the current CRL. The separate Home
  record is removed from the import file by the operator. This keeps the rights to the
  broker apart from the local names and rules of home automation.
