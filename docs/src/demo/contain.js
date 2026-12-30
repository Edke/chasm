// Keeps the demo from reaching the page that frames it: `focus()` would take
// the page's keys, `scrollIntoView()` would scroll it, and storage is shared.
{
  let focused = null;
  Object.defineProperty(document, 'activeElement', { get: () => (focused?.isConnected ? focused : document.body) });
  const move = (to) => {
    if (focused === to) return;
    const from = focused;
    focused = to;
    from?.classList.remove('focused');
    from?.dispatchEvent(new FocusEvent('blur'));
    from?.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: to }));
    to?.classList.add('focused');
    to?.dispatchEvent(new FocusEvent('focus'));
    to?.dispatchEvent(new FocusEvent('focusin', { bubbles: true, relatedTarget: from }));
  };
  HTMLElement.prototype.focus = function () {
    move(this);
  };
  HTMLElement.prototype.blur = function () {
    if (focused === this) move(null);
  };

  Element.prototype.scrollIntoView = function () {
    for (let box = this.parentElement; box; box = box.parentElement) {
      if (!/auto|scroll/.test(getComputedStyle(box).overflow)) continue;
      const outer = box.getBoundingClientRect();
      const inner = this.getBoundingClientRect();
      if (inner.top < outer.top) box.scrollTop -= outer.top - inner.top;
      else if (inner.bottom > outer.bottom) box.scrollTop += inner.bottom - outer.bottom;
      return;
    }
  };

  const stored = { getItem: () => null, setItem() {}, removeItem() {} };
  for (const name of ['localStorage', 'sessionStorage']) Object.defineProperty(window, name, { value: stored });
}
