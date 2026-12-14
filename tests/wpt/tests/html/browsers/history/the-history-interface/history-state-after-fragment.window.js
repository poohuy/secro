promise_test(async t => {
  const frame = document.createElement("iframe");
  t.add_cleanup(() => frame.remove());
  const loaded = new Promise(resolve => { frame.onload = resolve; });
  frame.src = "/common/blank.html";
  document.body.append(frame);
  await loaded;

  const win = frame.contentWindow;
  const history = win.history;
  history.pushState(null, "", "#saved");
  history.replaceState({
    file: new win.Blob(["entry data"]),
    point: new win.DOMPoint(12, 34),
  }, "", "");
  assert_equals(win.location.hash, "#saved");

  const changed = new Promise(resolve => {
    win.addEventListener("hashchange", resolve, {once: true});
  });
  win.location.hash = "next";
  await changed;
  assert_equals(history.state, null);

  const restored = new Promise(resolve => {
    win.addEventListener("popstate", resolve, {once: true});
  });
  history.back();
  const event = await restored;
  assert_equals(win.location.hash, "#saved");
  assert_equals(await event.state.file.text(), "entry data");
  assert_equals(history.state.point.x, 12);
  assert_equals(history.state.point.y, 34);
}, "Fragment navigation clears the classic state and back restores its structured data");
