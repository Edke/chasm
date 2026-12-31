/**
 * Drawings whose notes can be sent to an agent. `data-step` goes from 0,
 * the notes, over 1, the agent at work, to 2, what it changed. Elements
 * with `data-at` show only in the steps that it lists.
 */
export function fixes(root: ParentNode) {
  for (const el of root.querySelectorAll<HTMLElement>('[data-fix]')) {
    const parts = [...el.querySelectorAll<HTMLElement>('[data-at]')];
    const send = el.querySelector<HTMLButtonElement>('[data-send]')!;
    const show = (step: number) => {
      el.dataset.step = String(step);
      for (const part of parts) part.hidden = !part.dataset.at!.includes(String(step));
      send.ariaDisabled = String(step === 1);
    };
    show(0);
    send.addEventListener('click', () => {
      if (el.dataset.step === '1') return;
      if (el.dataset.step === '2') {
        show(0);
        el.style.minHeight = '';
        return;
      }
      // The page below, and the chasm beside it, stay where they are.
      el.style.minHeight = `${el.offsetHeight}px`;
      show(1);
      setTimeout(() => show(2), 1900);
    });
  }
}
