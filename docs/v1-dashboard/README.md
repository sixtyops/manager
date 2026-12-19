# Manager v1 dashboard

These renders use synthetic data and the dashboard source from [`v1.4.1-dev10`](https://github.com/sixtyops/manager/releases/tag/v1.4.1-dev10) (`df2b71bebfea`), the latest v1 build recorded on treehouse prod sixtyops manager. See the production record in [#316](https://github.com/sixtyops/manager/issues/316)

- **Rain Fade Tolerance** plots each CPE's estimated rain tolerance (mm/h) against link distance. Climate sets the 99.9% and 99.99% reference lines and health bands. [Desktop](rain-fade-desktop.jpg) · [Mobile](rain-fade-mobile.jpg)
- **Signal vs Distance** plots measured signal (dBm) against link distance. It keeps the rain health colors and marks the MCS1 floor and any gap below target RSSI. [Desktop](signal-distance-desktop.jpg) · [Mobile](signal-distance-mobile.jpg)
- Selecting a site or device filters the points. Hover shows link details. Clicking a CPE point selects it. Red diamonds mark offline APs.
