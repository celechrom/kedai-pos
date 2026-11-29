// Static showcase: forms and server-only links do nothing except explain that this is a demo.
(function () {
  var ms = document.documentElement.lang === 'ms';
  var text = ms
    ? 'Ini demo: perubahan tidak disimpan. Pasang Sini Mart pada pelayan untuk menggunakannya sepenuhnya.'
    : "This is a demo: changes aren't saved. Run Sini Mart on a server to use it for real.";
  var t;
  function toast() {
    var old = document.querySelector('.demo-toast');
    if (old) old.remove();
    var d = document.createElement('div');
    d.className = 'demo-toast';
    d.textContent = text;
    document.body.appendChild(d);
    clearTimeout(t);
    t = setTimeout(function () { d.remove(); }, 3500);
  }
  document.addEventListener('submit', function (e) {
    e.preventDefault();
    e.stopImmediatePropagation();
    toast();
  }, true);
  document.addEventListener('click', function (e) {
    var a = e.target.closest && e.target.closest('a[data-demo-off]');
    if (a) { e.preventDefault(); toast(); }
  }, true);
})();
