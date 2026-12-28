"""Local-only Parlia integration test. Run via the ignored local_frame_cluster Rust test."""

from contextlib import ExitStack
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time


HOST = "127.0.0.1"
NODE = os.environ["BSC_FRAME_NODE"]
DATA = json.load(sys.stdin)
TRANSFERS = [DATA["ec"], DATA["pq"]]
PORTS = set()


def port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        number = sock.getsockname()[1]
    if number in PORTS:
        return port()
    PORTS.add(number)
    return number


def until(label, check, timeout=35):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if check():
                return
        except (ConnectionError, TimeoutError):
            pass  # HTTP may not be listening during startup.
        time.sleep(0.12)
    raise TimeoutError(label)


class Node:
    def __init__(self, root, name, mine=False, announce_only=False):
        self.root, self.name = root, name
        self.mine, self.announce_only = mine, announce_only
        self.http, self.auth, self.p2p = port(), port(), port()
        self.process = None

    def start(self):
        directory = self.root / self.name
        env = {k: v for k, v in os.environ.items() if not k.startswith(("RETH_", "BSC_"))}
        args = [
            NODE, "node", "--chain", self.root / "genesis.json", "--datadir", directory,
            "--disable-discovery", "--no-persist-peers", "--trusted-only", "--nat", "none",
            "--addr", HOST, "--port", str(self.p2p), "--http", "--http.addr", HOST,
            "--http.port", str(self.http), "--http.api", "eth,net,admin,txpool,miner",
            "--authrpc.addr", HOST, "--authrpc.port", str(self.auth),
            "--ipcpath", self.root / (self.name + ".ipc"), "--color", "never",
            "--log.file.directory", directory / "logs", "--mev.grpc.disable",
            "--mining.min-gas-tip", "1",
        ]
        if self.mine:
            env["BSC_PRIVATE_KEY"] = "09" * 32  # Synthetic genesis validator only.
            args += ["--mining.enabled", "--mining.gas-limit", "40000000",
                     "--mev.delegate-admission-to-sentry=true"]
        if self.announce_only:
            args += ["--tx-propagation-mode", "max:0"]
        with (self.root / (self.name + ".log")).open("a") as log:
            self.process = subprocess.Popen(args, env=env, stdout=log, stderr=subprocess.STDOUT)
        until(self.name + " startup", lambda: self.height() >= 0)
        assert int(self.rpc("eth_chainId"), 16) == 8141001

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.send_signal(signal.SIGINT)
            try:
                self.process.wait(15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
                raise

    def rpc(self, method, *args, error=None):
        if self.process.poll() is not None:
            raise RuntimeError(f"{self.name} exited with {self.process.returncode}")
        conn = http.client.HTTPConnection(HOST, self.http, timeout=6)
        try:
            body = dict(jsonrpc="2.0", id=1, method=method, params=args)
            conn.request("POST", "/", json.dumps(body), {"Content-Type": "application/json"})
            response = json.loads(conn.getresponse().read())
        finally:
            conn.close()
        if error:
            actual = response.get("error", {})
            assert (actual.get("code"), actual.get("message")) == error, (method, actual)
            return
        if "error" in response:
            raise RuntimeError(self.name, method, response["error"])
        return response["result"]

    def height(self):
        return int(self.rpc("eth_blockNumber"), 16)

    def block(self, height):
        return self.rpc("eth_getBlockByNumber", height, False)

    def balance(self, address):
        return int(self.rpc("eth_getBalance", address, "latest"), 16)

    def pending(self):
        return int(self.rpc("txpool_status")["pending"], 16)

    def receipts(self):
        return [self.rpc("eth_getTransactionReceipt", tx["id"]) for tx in TRANSFERS]


def connect(dialer, listener):
    # Trust just the dialer's ID on the listener. Simultaneous outbound dials
    # can leave both peers disconnected after duplicate-session resolution.
    client = dialer.rpc("admin_nodeInfo")["enode"].split("@")[0]
    server = listener.rpc("admin_nodeInfo")["enode"].split("@")[0]
    listener.rpc("admin_addTrustedPeer", client)
    address = f"{server}@{HOST}:{listener.p2p}"
    dialer.rpc("admin_addTrustedPeer", address)
    dialer.rpc("admin_addPeer", address)
    until("peer connection", lambda: int(dialer.rpc("net_peerCount"), 16) > 0 and
          int(listener.rpc("net_peerCount"), 16) > 0)


def submit(node):
    for tx in TRANSFERS:
        assert node.rpc("eth_sendRawTransaction", tx["raw"]) == tx["id"]


def check_pending(node):
    until(node.name + " pending transfers", lambda: node.pending() == 2)
    assert node.receipts() == [None, None]
    assert node.balance(DATA["recipient"]) == 0
    for tx in TRANSFERS:
        pending = node.rpc("eth_getTransactionByHash", tx["id"])
        assert pending["type"] == "0x6" and pending["blockHash"] is None
        assert pending["from"] == tx["sender"] and pending["hash"] == tx["id"]
        assert node.rpc("eth_getRawTransactionByHash", tx["id"]) == tx["raw"]
        assert node.balance(tx["sender"]) == DATA["balance"]
        assert node.rpc("eth_getTransactionCount", tx["sender"], "latest") == "0x0"


def check_mined(node):
    until(node.name + " inclusion", lambda: all(node.receipts()) and node.pending() == 0)
    receipts = node.receipts()
    assert node.balance(DATA["recipient"]) == 2 * DATA["value"]
    for tx, receipt in zip(TRANSFERS, receipts):
        assert receipt["type"] == "0x6" and receipt["status"] == "0x1"
        assert receipt["transactionHash"] == tx["id"]
        assert receipt["payer"] == receipt["from"] == tx["sender"]
        assert [f["status"] for f in receipt["frameReceipts"]] == ["0x1"] * 3
        transfer, = receipt["logs"]
        assert int(transfer["data"], 16) == DATA["value"]
        assert int(transfer["topics"][1], 16) == int(tx["sender"], 16)
        assert int(transfer["topics"][2], 16) == int(DATA["recipient"], 16)
        assert int(receipt["effectiveGasPrice"], 16) == DATA["price"]
        fee = int(receipt["gasUsed"], 16) * DATA["price"]
        assert node.balance(tx["sender"]) == DATA["balance"] - DATA["value"] - fee
        assert node.rpc("eth_getTransactionCount", tx["sender"], "latest") == "0x1"
        block = node.block(receipt["blockNumber"])
        assert block["hash"] == receipt["blockHash"] and tx["id"] in block["transactions"]
        assert node.rpc("eth_getRawTransactionByHash", tx["id"]) == tx["raw"]
    print(node.name, [(r["blockHash"], int(r["gasUsed"], 16)) for r in receipts])
    return receipts


def admission(validator, peer):
    validator.start()
    validator.rpc("miner_stop")
    for tx in TRANSFERS:
        validator.rpc("eth_sendRawTransaction", tx["raw"],
                      error=(-32000, "transaction type not supported"))
    peer.start()
    connect(validator, peer)
    validator.rpc("miner_start")
    until("both nodes active", lambda: validator.height() and peer.height())
    validator.rpc("miner_stop")

    def reject(name, reason):
        validator.rpc("eth_sendRawTransaction", DATA[name]["raw"],
                      error=(-32000, "EIP-8141: " + reason))

    reject("sponsor", "expected one sender-paid transfer")
    reject("over", "verification gas budget exceeded")
    reject("bad", "sender authorization failed")
    assert validator.pending() == 0
    submit(validator)
    reject("bad", "sender authorization failed")
    for node in (validator, peer):
        check_pending(node)
    for tx in TRANSFERS:
        pending = peer.rpc("eth_getTransactionByHash", tx["id"])
        fields = ("type", "chainId", "from", "nonce", "frames", "maxFee",
                  "maxPriorityFeePerGas", "nonceKeys")
        request = {k: pending[k] for k in fields if k in pending}
        peer.rpc("eth_call", request, "0x0", error=(-32602, "EIP-8141 is not active on BSC"))
        assert peer.rpc("eth_call", request, "latest") == "0x"
    print("Activation, policy, witness checks, hash propagation and eth_call passed")
    validator.rpc("miner_start")
    mined = check_mined(peer)
    assert check_mined(validator) == mined
    peer.stop()
    peer.start()
    assert check_mined(peer) == mined
    print("Independent import and restart passed")


def reorg(first, peer, second, follower):
    first.start()
    first.rpc("miner_stop")
    peer.start()
    connect(first, peer)
    submit(first)
    first.rpc("miner_start")
    original = check_mined(peer)
    first.stop()
    until("original validator disconnected", lambda: peer.rpc("net_peerCount") == "0x0")

    # Start a separate, empty fork from the same genesis and validator key.
    second.start()
    follower.start()
    connect(second, follower)
    until("longer empty fork", lambda: second.height() >= peer.height() + 2)
    height = original[0]["blockNumber"]
    alternate = second.block(height)["hash"]
    assert alternate != original[0]["blockHash"]
    connect(peer, second)
    until("fork switch", lambda: peer.block(height)["hash"] == alternate)
    check_pending(peer)
    check_pending(second)
    print("Reorg rolled back both credits and restored both pending transfers")
    replaced = check_mined(peer)
    assert check_mined(second) == replaced
    for old, new in zip(original, replaced):
        assert new["blockHash"] != old["blockHash"]
    print("Both transfers re-included exactly once")


def run(scenario):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="frames-") as tmp:
        root = Path(tmp)
        genesis = DATA["genesis"]
        now = int(time.time()) - 4
        genesis["timestamp"] = hex(now)
        genesis["config"]["experimentalFrameTime"] = now + 1 if scenario == admission else 0
        (root / "genesis.json").write_text(json.dumps(genesis))
        nodes = [Node(root, "validator", True, scenario == admission), Node(root, "peer")]
        if scenario == reorg:
            nodes.extend([Node(root, "second", True), Node(root, "follower")])
        try:
            with ExitStack() as stack:
                for node in nodes:
                    stack.callback(node.stop)
                scenario(*nodes)
        except Exception:
            for log in root.glob("*.log"):
                print(log.name, *log.read_text(errors="replace").splitlines()[-6:], sep="\n")
            raise


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Python assertions must be enabled")
    print("ECDSA and leanSPHINCS IDs", [tx["id"] for tx in TRANSFERS])
    run(admission)
    run(reorg)
