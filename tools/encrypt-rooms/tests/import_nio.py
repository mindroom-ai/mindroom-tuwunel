"""Import a migration fixture with the same API used by matrix-nio clients."""

import sys
from pathlib import Path

from nio.crypto import Olm
from nio.store import SqliteMemoryStore

user = "@alice:example.com"
device = "EXAMPLE"
store = SqliteMemoryStore(user, device)
olm = Olm(user, device, store)
export, passphrase_file = sys.argv[1:]
olm.import_keys(export, Path(passphrase_file).read_text().rstrip("\r\n"))
assert len(list(olm.inbound_group_store)) == 1
print("matrix-nio Olm.import_keys(): imported one Megolm session")
