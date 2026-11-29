// Small progressive enhancements for the back office. Pages work without it except line editors.
(function () {
  // mobile sidebar
  document.addEventListener('click', function (e) {
    if (e.target.closest('[data-toggle-nav]')) document.body.classList.toggle('nav-open');
  });

  // confirm before destructive POSTs: <form data-confirm="Delete this item?">
  document.addEventListener('submit', function (e) {
    var f = e.target;
    var msg = f.getAttribute && f.getAttribute('data-confirm');
    if (msg && !window.confirm(msg)) e.preventDefault();
  });

  // Line editors:
  // <table data-lines> <tbody> rows... </tbody> </table>
  // <template data-line-template> <tr>...</tr> </template> placed right after the table
  // <button type="button" data-add-line> adds a row; <button type="button" data-remove-line> removes its row.
  document.addEventListener('click', function (e) {
    var add = e.target.closest('[data-add-line]');
    if (add) {
      var scope = add.closest('[data-line-editor]') || document;
      var tpl = scope.querySelector('template[data-line-template]');
      var body = scope.querySelector('table[data-lines] tbody');
      if (tpl && body) {
        body.appendChild(tpl.content.cloneNode(true));
        var rows = body.querySelectorAll('tr');
        var first = rows[rows.length - 1].querySelector('input, select');
        if (first) first.focus();
      }
    }
    var rm = e.target.closest('[data-remove-line]');
    if (rm) {
      var tr = rm.closest('tr');
      if (tr) tr.remove();
    }
  });
})();
