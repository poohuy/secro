let releaseInstall, releaseActivate;
const dependency = "data:text/javascript,self.importedAtInstall=true";
const phases = [];
self.oninstall = event => {
    phases.push("install");
    if (self.registration.scope.endsWith("/slow-install/")) {
        event.waitUntil(new Promise(resolve => setTimeout(resolve, 30000)));
        return;
    }
    if (self.registration.scope.endsWith("/slow-activate/")) return;
    const gate = new Promise(resolve => { releaseInstall = resolve; });
    event.waitUntil(gate);
    gate.then(() => event.waitUntil(Promise.resolve().then(() => {
        if (self.registration.scope.endsWith("/rejected/")) throw Error("fixture rejection");
        importScripts(dependency);
        phases.push("installed");
    })));
};
self.onactivate = event => {
    phases.push("activate");
    if (self.registration.scope.endsWith("/slow-activate/")) {
        event.waitUntil(new Promise(resolve => setTimeout(resolve, 30000)));
        return;
    }
    event.waitUntil(new Promise(resolve => { releaseActivate = resolve; }).then(() => {
        importScripts(dependency);
        phases.push("activated");
    }));
};
self.onmessage = event => {
    if (event.data === "finish install") releaseInstall();
    if (event.data === "finish activate") releaseActivate();
    event.ports[0].postMessage({phases, imported: !!self.importedAtInstall});
};
self.oncookiechange = event => {
    if (event.changed.some(cookie => cookie.name === "activationMarker")) phases.push("cookie");
};
