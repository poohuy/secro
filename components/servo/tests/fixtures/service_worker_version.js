importScripts("/version-dependency.js");
let completeInstall;
self.addEventListener("install", event => {
    if (self.location.search !== "?first") {
        event.waitUntil(new Promise((resolve, reject) => {
            completeInstall = commit => commit ? resolve() : reject(Error("rejected revision"));
        }));
    }
});
self.addEventListener("message", event => {
    if (event.data === "update" || event.data === "unregister") {
        const operation = event.data === "update" ?
            self.registration.update().then(result => result === self.registration) :
            self.registration.unregister();
        event.waitUntil(operation.then(
            value => event.ports[0].postMessage(value),
            error => event.ports[0].postMessage(error.name)
        ));
        return;
    }
    event.ports[0].postMessage(event.data === "dependency" ? self.dependency : self.location.search);
    if (event.data === "install" || event.data === "reject") {
        completeInstall(event.data === "install");
    }
});
