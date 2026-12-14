// The document and its dedicated worker use the normal IndexedDB and Fetch APIs.
async function openDatabase() {
    return new Promise((resolve, reject) => {
        const req = indexedDB.open("profile-ownership", 1);
        req.onupgradeneeded = () => req.result.createObjectStore("records");
        req.onerror = () => reject(req.error);
        req.onsuccess = () => resolve(req.result);
    });
}
async function accessRecord(marker) {
    const db = await openDatabase();
    try {
        return await new Promise((resolve, reject) => {
            const tx = db.transaction("records", marker ? "readwrite" : "readonly");
            const records = tx.objectStore("records");
            const get = records.get("marker");
            let previous;
            get.onsuccess = () => {
                previous = get.result;
                if (marker) records.put(marker, "marker");
            };
            tx.oncomplete = () => resolve(previous ?? "empty");
            tx.onabort = () => reject(tx.error);
        });
    } finally { db.close(); }
}
if (typeof document === "undefined") {
    onmessage = async () => {
        try {
            const response = await fetch("/owner-host");
            if (!response.ok) throw Error("owner-host HTTP " + response.status);
            postMessage([await accessRecord(), await response.text()]);
        } catch (error) { postMessage(["ERROR", String(error)]); }
    };
} else {
    (async () => {
        const marker = new URL(location.href).searchParams.get("marker");
        const old = await accessRecord(marker);
        const worker = new Worker("/owner.js");
        try {
            const [read, host] = await new Promise((resolve, reject) => {
                worker.onmessage = e => resolve(e.data);
                worker.onerror = e => reject(Error(e.message));
                worker.postMessage("read");
            });
            document.title = ["owner", old, read, host].join(",");
        } finally { worker.terminate(); }
    })().catch(e => document.title = "owner,ERROR," + e);
}
