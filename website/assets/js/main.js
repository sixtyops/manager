// Copy buttons only. Each button names its source element in data-copy.
document.querySelectorAll('[data-copy]').forEach((btn) => {
  const source = document.querySelector(btn.dataset.copy);
  const status = btn.parentElement.querySelector('[aria-live]');
  if (!source) return;
  btn.addEventListener('click', async () => {
    let done = 'Copied';
    try {
      await navigator.clipboard.writeText(source.textContent.trim());
    } catch {
      const range = document.createRange();
      range.selectNodeContents(source);
      getSelection().removeAllRanges();
      getSelection().addRange(range);
      done = 'Selected. Copy it with your keyboard.';
    }
    if (status) status.textContent = done;
    setTimeout(() => { if (status) status.textContent = ''; }, 2500);
  });
});
