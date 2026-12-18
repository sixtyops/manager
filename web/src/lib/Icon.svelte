<script module>
  const paths = {
    filter: 'M3 4h18l-7 8v6l-4 2v-8z',
    refresh: 'M20 5v6h-6M4 19v-6h6M20 11a8 8 0 0 0-14-4M4 13a8 8 0 0 0 14 4',
    add: 'M5 12h14M12 5v14',
    addSite:
      'M14 4a7 7 0 0 0-12 5c0 4 7 12 7 12s6-7 7-11M11 9a2 2 0 1 1-4 0 2 2 0 1 1 4 0M19 2v7m-3.5-3.5h7',
    edit: 'M4 16 17 3a2 2 0 0 1 3 0l1 1a2 2 0 0 1 0 3L8 20l-5 1zM15 5l4 4',
    trash: 'M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7m4-7v7',
    close: 'M5 5l14 14M19 5 5 19',
    fleet: 'M9 3h6v5H9zM2 16h7v5H2zm13 0h7v5h-7zM12 8v4m-7 4v-4h14v4',
    firmware: 'M12 3v12m-5-5 5 5 5-5M3 15v5h18v-5',
    more: 'M4 12a1 1 0 1 0 2 0 1 1 0 1 0-2 0m7 0a1 1 0 1 0 2 0 1 1 0 1 0-2 0m7 0a1 1 0 1 0 2 0 1 1 0 1 0-2 0',
    backup: 'M3 5h18v5H3zm2 5v11h14V10m-9 5h4',
    site: 'M12 22S4 14 4 9a8 8 0 1 1 16 0c0 5-8 13-8 13zM9 9a3 3 0 1 0 6 0 3 3 0 1 0-6 0',
    exponential: 'M2 21h20M4 17v-1m5 1v-3m5 3v-7m5 7V3',
    linear: 'M2 21h20M4 17V7m5 10V7m5 10V7m5 10V7',
    all: 'M2 21h20M6 17V3h12v14z',
    progress: 'M5 20V9m7 11V4m7 16v-7',
    search: 'M18 10a8 8 0 1 1-16 0 8 8 0 1 1 16 0M16 16l6 6',
    monitor: 'M2 12h4l3-8 5 16 3-8h5',
    radio:
      'M4 6a11 11 0 0 0 0 12M20 6a11 11 0 0 1 0 12M8 8a6 6 0 0 0 0 8M16 8a6 6 0 0 1 0 8M14 12a2 2 0 1 1-4 0 2 2 0 1 1 4 0',
    bell: 'M4 17h16l-2-3V9a6 6 0 0 0-12 0v5zM10 20q2 2 4 0',
    home: 'M3 5q0-2 2-2h5v7H3zM14 3h5q2 0 2 2v5h-7zM3 14h7v7H5q-2 0-2-2zM14 14h7v5q0 2-2 2h-5z',
    timing: 'M21.5 12a9.5 9.5 0 1 1-19 0 9.5 9.5 0 1 1 19 0M12 6.5V12l4 2.5',
    versions: 'M2 7l10-5 10 5-10 5zM2 12l10 5 10-5M2 17l10 5 10-5',
    config:
      'M3 6h3m4 0h11M3 18h11m4 0h3M3 12h7m4 0h7M10 6a2 2 0 1 1-4 0 2 2 0 1 1 4 0M14 12a2 2 0 1 1-4 0 2 2 0 1 1 4 0M18 18a2 2 0 1 1-4 0 2 2 0 1 1 4 0',
    drift: 'M3 7h17l-4-4m5 14H4l4 4',
    connected: 'M10 7l3-3a5 5 0 0 1 7 7l-3 3M14 17l-3 3a5 5 0 0 1-7-7l3-3M8 16l8-8',
    untrusted:
      'M5 11h14a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-8a1 1 0 0 1 1-1ZM8 11V7a4 4 0 0 1 7.7-1.5M12 15v2M18 9l3-3',
    warning: 'M12 3 1.5 21h21L12 3ZM12 10v4m0 3v.2',
    unknown: 'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M9 9a3 3 0 1 1 4.5 2.6Q12 12.5 12 14m0 3v.1',
    offline: 'M11 6l2-2a5 5 0 0 1 7 7l-2 2M13 18l-2 2a5 5 0 0 1-7-7l2-2M7 3v4H3m14 14v-4h4',
    hold: 'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M10 9v6m4-6v6',
    snooze: 'M21 13A9 9 0 1 1 11 3a7 7 0 0 0 10 10z',
    resume: 'M7 4l13 8-13 8z',
    download: 'M12 3v12m-5-5 5 5 5-5M4 21h16',
    chev: 'M9 5l7 7-7 7',
    arrow: 'M3 12h18m-7-7 7 7-7 7',
    lock: 'M5 10h14v11H5zM8 10V7a4 4 0 1 1 8 0v3M12 15v2',
    target: 'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0M12 12h.1',
    verified: 'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M7.5 12l3 3 6-6',
    check: 'M4 12l5 5L20 6',
    pin: 'M14 3l7 7-4 1-4 5v4l-9-9h4l5-4zM9 15l-6 6',
  };
</script>

<script>
  let { name, tone = name === 'chev' ? 'chev' : '' } = $props();
</script>

<svg class="icon {tone}" viewBox="0 0 24 24" aria-hidden="true"><path d={paths[name]} /></svg>
