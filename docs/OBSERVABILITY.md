# Operational Observability

## Model export

Agent v1 tidak membuka endpoint metrics HTTP. Telemetry operasional dikirim keluar melalui heartbeat terautentikasi ke control plane, command event/log, dan structured log lokal. Ini menjaga node tidak memiliki control atau metrics surface publik yang dapat disalahgunakan.

Nama metric/logical counter yang stabil untuk dashboard atau collector:

- `commands_total`, `commands_failed_total`, `command_duration`;
- `active_commands`, `active_builds`, `build_duration`, `build_failures`;
- `active_workloads`, `health_failures`, `reconciliation_failures`;
- `api_request_failures`, `runtime_cleanup_total`.

Agent mengirim snapshot yang tersedia pada heartbeat (resource node dan workload). Counter historis dapat dikumpulkan control plane dari lifecycle event; Agent tidak menyimpan time-series lokal tanpa retention policy.

Untuk metrik per project, Agent mengambil satu sampel `docker stats --no-stream` paling sering sekali per `SAKALA_METRICS_INTERVAL_SECONDS` (default 60 detik) dan mengirim CPU, memori, dan `RestartCount` setiap container workload sebagai `metadata.workloads.metrics` di heartbeat berikutnya. Agent tidak menyimpan sampel lama; rangkuman per menit dan retensinya milik control plane. Sampel yang gagal hanya menghilangkan list itu dan dicatat sekali sebagai `WARN` sampai sampel kembali berhasil. Lihat [Metrik workload](AGENT_API.md#metrik-workload).

Log follower dipantau worker kesehatan runtime (`SAKALA_RUNTIME_HEALTH_INTERVAL_SECONDS`, default 30 detik). Setiap putaran memasang lagi follower untuk container workload yang berjalan tanpa follower, dan mencatat `log followers attached again to running workloads` (INFO, field `started`) bila ada, atau `log follower pass failed` (WARN) bila listing Docker gagal. Satu putaran dibatasi 30 detik. Lihat [Follower yang hilang](AGENT_API.md#follower-yang-hilang).

Untuk uptime, bila `SAKALA_WORKLOAD_PROBE_INTERVAL_SECONDS` di atas 0, Agent mengirim satu `GET /` dari container router ke setiap replika web yang berjalan sekali per interval, paling banyak 4 sekaligus, dan mengirim satu hasil per deployment sebagai `metadata.workloads.probes` di heartbeat berikutnya. Agent tidak menyimpan riwayat; hitungan gagal berturut-turut dan insiden milik control plane. Putaran yang gagal dicatat sekali sebagai `WARN` (`uptime probe round failed`) sampai putaran berikutnya berhasil (`INFO`). Lihat [Probe uptime](AGENT_API.md#probe-uptime).

Untuk idle sleep, Agent membaca counter `caddy_http_requests_total` milik Caddy runtime lewat admin endpoint lokal di dalam container Caddy (`127.0.0.1:2019`, melalui `docker exec`). Yang disimpan hanya total request dan waktu request terakhir per host di memori, lalu dikirim sebagai `metadata.workloads.traffic` pada heartbeat. Agent tidak mengekspor, menyimpan ke disk, atau meneruskan metrics Caddy, dan tidak membaca IP atau path pengunjung. Probe uptime tidak lewat server HTTP Caddy sehingga tidak ikut terhitung di counter ini. Lihat [Caddy Integration](CADDY_INTEGRATION.md#route-tidur-dan-counter-request).

## Security boundary

- Tidak ada listener HTTP metrics atau command pada Agent.
- Tidak ada endpoint yang dapat digunakan untuk menjalankan command runtime.
- Structured log dan outbound reporting tidak memuat credential repository, environment secret, atau payload deployment mentah.
- Export tambahan (Prometheus scrape atau OTLP) harus opt-in dengan kontrak, autentikasi, bind address, dan retention yang ditinjau sebelum diaktifkan.
