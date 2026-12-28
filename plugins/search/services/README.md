# Search services on the plugin's page

What lives where, and what for.

| Where | What for |
|---|---|
| `services.json` | What the cards say: name, a line about the service, the link to get a key, the order. English and Russian. Edit this one |
| `sign.py` | Checks the list against `plugin.json` and signs it. The key comes on stdin and is written nowhere |
| `publish.sh` | Decrypts the key, calls `sign.py`, uploads the result |
| `../plugin.json`, `config_schema` → `x-choices` | What choosing a service means for the plugin: which settings to write, where its key goes, which host to let through, how to check it |
| `../src/request.rs`, `../src/handler.rs` | The code that talks to each service |
| <https://dl.vynkor.win/desktop/choices/search.json> | The published, signed list. Every app reads it when the plugin's page is opened, once a day at most |
| vynkor-desktop, `crates/app-core/src/choices.rs` | Reads both parts and shows the cards. It knows no service by name |

## Change a text, a link or the order

1. Edit `services.json` and commit: `publish.sh` refuses uncommitted changes.
2. Put the R2 credentials into the environment and publish:

   ```sh
   set -a; . <plugins checkout>/.env; set +a
   plugins/search/services/publish.sh
   ```

   gpg asks for the passphrase of the app's update key. `VYNKOR_UPDATE_PASSFILE=<file>` takes it
   from a file. The key is not the one of the plugin store.
3. No release is needed. An app that has a list already sees the new one within a day.

## Take a service away

Remove it from `services.json` and publish. Whoever has chosen it keeps it: their settings stay.

## Add a service

1. Teach the plugin its API (`src/`), and `SEARCH_PLUGIN_PROVIDER` its name.
2. Describe it in `x-choices` and in `services.json` under the same id; `sign.py` refuses an id that
   `plugin.json` does not have.
3. Release the plugin first, then publish the list. An older plugin shows such a card with a
   request to update.
