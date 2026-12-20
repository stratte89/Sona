#!/usr/bin/env python3
"""Evaluate JavaScript in a running Sona desktop instance's page, through WebKitGTK's
remote inspector. Start the instance with it switched on:

    ./app.sh a <binary> WEBKIT_INSPECTOR_HTTP_SERVER=127.0.0.1:9471

(release builds are inspectable; no devtools feature needed), then

    ./wi.py 9471 'document.title'                          print the value as JSON
    ./wi.py 9471 "__TAURI_INTERNALS__.invoke('call_status')"  promises are awaited
    ./wi.py 9471 -f file.js                                 evaluate a file

http://127.0.0.1:9471/ in a browser lists the page too (WebKit's own inspector UI).
Needs python3-websockets.

Protocol notes (WebKit, not Chrome): the socket is ws://host:port/socket/1/1/WebPage; the
page is a target announced by `Target.targetCreated`; commands go to it wrapped in
`Target.sendMessageToTarget` and answers come back in `Target.dispatchMessageFromTarget`.
A promise result is awaited with `Runtime.awaitPromise`.
"""
import asyncio
import json
import sys
import urllib.request

import websockets


def socket_url(port):
    """The page's inspector socket. Read from the listing page, so a second webview (none
    today) or a renumbered target does not silently send us to the wrong one."""
    html = urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=5).read().decode()
    i = html.find("/socket/")
    if i < 0:
        raise RuntimeError("no inspectable page listed yet")
    j = html.find("'", i)
    return f"ws://127.0.0.1:{port}" + html[i:j]


class Page:
    def __init__(self, ws):
        self.ws = ws
        self.target = None
        self.n = 0

    async def open(self):
        while self.target is None:
            m = json.loads(await asyncio.wait_for(self.ws.recv(), 10))
            if m.get("method") == "Target.targetCreated":
                info = m["params"]["targetInfo"]
                if info.get("type") == "page":
                    self.target = info["targetId"]

    async def call(self, method, params, timeout):
        self.n += 1
        my = self.n
        inner = json.dumps({"id": my, "method": method, "params": params})
        await self.ws.send(json.dumps({"id": 100000 + my, "method": "Target.sendMessageToTarget",
                                       "params": {"targetId": self.target, "message": inner}}))
        loop = asyncio.get_running_loop()
        end = loop.time() + timeout
        while True:
            left = end - loop.time()
            if left <= 0:
                raise TimeoutError(f"{method}: no answer in {timeout}s")
            m = json.loads(await asyncio.wait_for(self.ws.recv(), left))
            if m.get("method") != "Target.dispatchMessageFromTarget":
                continue
            r = json.loads(m["params"]["message"])
            if r.get("id") == my:
                if "error" in r:
                    raise RuntimeError(json.dumps(r["error"]))
                return r["result"]

    async def evaluate(self, expr, timeout=30):
        r = await self.call("Runtime.evaluate", {"expression": expr, "returnByValue": False,
                                                 "doNotPauseOnExceptionsAndMuteConsole": True}, timeout)
        if r.get("wasThrown"):
            return {"__error__": r["result"].get("description", "exception")}
        res = r["result"]
        if res.get("type") == "object" and res.get("className") == "Promise":
            r = await self.call("Runtime.awaitPromise", {"promiseObjectId": res["objectId"],
                                                         "returnByValue": True}, timeout)
            if r.get("wasThrown"):
                return {"__error__": r["result"].get("description", str(r["result"].get("value")))}
            return r["result"].get("value")
        if res.get("type") == "object" and "objectId" in res:
            r = await self.call("Runtime.callFunctionOn", {
                "objectId": res["objectId"], "functionDeclaration": "function(){return this}",
                "returnByValue": True}, timeout)
            return r["result"].get("value")
        return res.get("value")


async def evaluate(port, expr, timeout=30):
    async with websockets.connect(socket_url(port), max_size=1 << 27, open_timeout=10) as ws:
        p = Page(ws)
        await p.open()
        return await p.evaluate(expr, timeout)


def run(port, expr, timeout=30):
    return asyncio.run(evaluate(port, expr, timeout))


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    port = int(sys.argv[1])
    expr = open(sys.argv[3]).read() if sys.argv[2] == "-f" else sys.argv[2]
    print(json.dumps(run(port, expr), indent=1))
