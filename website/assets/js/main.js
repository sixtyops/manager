// SixtyOps — Single Page JS

document.addEventListener('DOMContentLoaded', () => {

  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  // Scroll-triggered fade-in (skipped when the visitor asks for reduced motion)
  const observer = new IntersectionObserver((entries) => {
    entries.forEach(entry => {
      if (entry.isIntersecting) {
        entry.target.classList.add('animate-fade-in-up');
        observer.unobserve(entry.target);
      }
    });
  }, { threshold: 0.1 });

  if (!reduceMotion) {
    document.querySelectorAll('[data-animate]').forEach(el => {
      el.style.opacity = '0';
      observer.observe(el);
    });
  }

  // Copy buttons for the install commands
  const copyStatus = document.getElementById('copy-status');
  document.querySelectorAll('[data-copy]').forEach(btn => {
    const source = document.querySelector(btn.dataset.copy);
    if (!source) return;
    const idle = btn.textContent;
    let timer;
    btn.addEventListener('click', async () => {
      let done = 'Copied';
      try {
        await navigator.clipboard.writeText(source.textContent.trim());
      } catch {
        // No clipboard access: select the command so the visitor can copy it.
        const range = document.createRange();
        range.selectNodeContents(source);
        const selection = window.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        done = 'Selected';
      }
      btn.textContent = done;
      if (copyStatus) copyStatus.textContent = done === 'Copied' ? 'Command copied' : 'Command selected. Copy it with your keyboard.';
      clearTimeout(timer);
      timer = setTimeout(() => { btn.textContent = idle; }, 2000);
    });
  });

  // Smooth scroll for anchor links
  document.querySelectorAll('a[href^="#"]').forEach(link => {
    link.addEventListener('click', (e) => {
      const id = link.getAttribute('href');
      if (id === '#') return;
      const target = document.querySelector(id);
      if (target) {
        e.preventDefault();
        const offset = 56; // nav height
        const y = target.getBoundingClientRect().top + window.pageYOffset - offset;
        window.scrollTo({ top: y, behavior: reduceMotion ? 'auto' : 'smooth' });
      }
    });
  });

});
