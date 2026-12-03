# Command Lifecycle

`sakala-api` adalah pemilik record command dan authorization. Agent hanya mengerjakan command yang diberikan melalui agent API.

## Status

```txt
Pending -> Claimed -> Running -> Succeeded
                            \-> Failed
Pending -> Cancelled
Pending -> Expired
```

Foundation mendefinisikan mapping status tersebut melalui `CommandStatus` dan helper transisi pada core. Connected agent hanya memproses command berstatus `Pending`; status lain yang tidak sengaja dikembalikan API dilewati dan dicatat sebagai warning. Protocol revision 4 juga mewajibkan bootstrap `GET /api/agent/v1/node-state` sebelum polling dimulai.

## Flow Connected Mode

```txt
1. Agent polling GET /api/agent/v1/commands.
2. Agent memilih command yang diterima.
3. Agent claim command.
4. `CommandDispatcher` meneruskan command ke port `RuntimeExecutor`.
5. Agent mengirim events/logs yang sudah direduksi dari secret.
6. Agent menandai complete atau fail.
```

Polling response memakai envelope `{ "data": [...] }`. Request lifecycle selalu membawa bearer token dan `X-Agent-Id`. Event/log memakai command UUID dari URL, sedangkan sequence dan relasi persistence dimiliki `sakala-api`.

## Runtime Executor

`NoopRuntimeExecutor` tetap default dan hanya mengirim event/log informasional. `DockerRuntimeExecutor` dapat dipilih operator untuk `InspectProject`, `DeployProject`, dan lifecycle workload. Ia mengirim event dan log melalui `RuntimeReporter` selama command berjalan, sehingga core tetap menjadi satu-satunya boundary report ke API dan redaksi secret.

`InspectProject` melakukan checkout immutable, menjalankan `railpack info`, memindai metadata repository, lalu mengembalikan `ProjectInspection` melalui completion result. Ia tidak membangun image atau mengubah runtime node.

Payload `DeployProject` wajib memuat repository GitHub public/private, full `commit_sha`, generated domain, internal port, builder, environment map, dan optional resource request. Private repository memakai credential lease sementara; runtime tidak menerima token atau command shell mentah dari payload.

## Contract Lifecycle v1

Command lifecycle memakai `project_id` dan `deployment_id` pada record command;
payload lifecycle v1 adalah object kosong. Docker executor menemukan workload melalui
label ownership yang dipasang saat deploy. Domain dan port untuk revalidasi route
tersimpan pada label managed container, sehingga API tidak mengirim ulang data yang
dapat drift dari deployment aktif.

| Command | Perilaku | Idempotensi |
| --- | --- | --- |
| `RestartProject` | Restart container aktif dengan graceful Docker stop timeout, tunggu readiness, lalu tulis dan validasi ulang route. Deployment yang semua container-nya exited atau sedang crash loop ikut di-restart, setelah pemeriksaan kapasitas seperti wake. | Deployment yang sedang tidur (route-nya halaman tidur) menghasilkan `runtime_workload_not_running`; tidak membuat deployment baru. |
| `StopProject` | Hapus route, stop lalu remove container. Image deployment tetap dipertahankan, kecuali payload membawa `remove_images: true`: setelah container hilang, semua image project yang tidak dipakai container lain ikut dihapus. | Bila container sudah tidak ada, route owned Agent tetap dinonaktifkan, image tetap dihapus bila diminta, dan command sukses idempoten. |
| `SleepProject` | Stop container, lalu ganti route project dengan route tidur (HTTP 503). Halamannya "Proyek sedang dinyalakan" secara default, atau "Proyek tidak tersedia" bila payload membawa `page: "unavailable"`. Container dan image tidak dihapus. | Container yang sudah stopped tetap sukses; container yang hilang menghasilkan drift/error karena tidak ada artifact untuk di-wake. |
| `WakeProject` | Cek kapasitas node seperti deploy, start kembali container hasil sleep, tunggu readiness, lalu tulis route biasa di atas route tidur dari label domain/port. Node penuh menghasilkan `runtime_capacity_exceeded` dan route tidur tetap terpasang. | Container yang sudah running hanya merevalidasi readiness dan route. |
| `HealthCheck` | Menginspeksi container managed dan mem-probe HTTP aplikasinya, lalu mengembalikan state running, ready, status Docker, reason aman, serta `error_code`. | Read-only. |
| `RefreshRoute` | Menolak container yang tidak ready; kemudian membangun ulang route deterministik dari label domain/port dan menjalankan validate/reload Caddy. | Menulis konten route yang sama secara atomik; aman diulang. |
| `ReconcileWorkload` | Melaporkan desired/actual state. Mutasi hanya dijalankan bila payload memuat aksi `restart_log_follower`, `cleanup_failed_candidate`, atau `restore_route` secara eksplisit. | Tanpa `actions` bersifat read-only; follower didedup per container, route deterministik, dan candidate hanya boleh berstatus Created/Exited/Dead. |
| `CleanupRuntime` | Menjalankan target GC yang disetujui: `stale_workspaces`, `stale_images`, dan/atau `stale_routes`. | Wajib `approved: true`; seluruh discovery/deletion dibatasi ownership Sakala dan aman diulang. |
| `DrainNode` | Mengubah node ke `draining`: workload aktif tetap berjalan, tetapi scheduler tidak mengklaim command workload baru. Setelah command aktif habis, node menjadi `drained`. | Aman diulang. |
| `ResumeNode` | Menjalankan runtime preflight; hanya bila tidak ada kegagalan fatal scheduler kembali menerima command workload. | Aman diulang saat node sudah active. |

### Deployment dengan beberapa replika

Semua command di atas bekerja pada seluruh replika sebuah deployment, yang ditemukan
lewat label `dev.sakala.project-id` dan `dev.sakala.deployment-id` yang sama. Deployment
satu replika berperilaku persis seperti sebelumnya.

| Command | Perbedaan untuk beberapa replika |
| --- | --- |
| `DeployProject` | Semua replika baru dinyalakan, lalu masing-masing harus ready dalam satu batas start sebelum route pindah. Satu replika gagal berarti deploy gagal, semua replika baru dihapus, dan route lama tetap. Kapasitas dicek untuk semua replika baru. Setelah route pindah, container lama yang masih berjalan dihentikan dalam satu `docker stop`, lalu dihapus. |
| `SleepProject`, `StopProject` | Semua replika dihentikan dalam satu `docker stop`, sehingga berbagi satu masa tenggang 10 detik. Sleep mempertahankan container; stop menghapus semuanya. |
| `WakeProject` | Kapasitas dicek untuk semua replika, lalu semuanya di-start. Route aktif begitu satu replika ready, karena router melewati replika yang belum bisa dihubungi. Bila tidak ada replika yang ready, semua replika yang di-start wake ini dihentikan lagi. |
| `RestartProject` | Semua replika di-restart, termasuk yang berhenti sendiri, lalu route ditulis ulang begitu satu replika ready. Bila tidak ada replika yang berjalan, kapasitas dicek dulu untuk semua replika, seperti wake; deployment yang sedang tidur tetap ditolak. |
| `HealthCheck` | `ready` bernilai `true` selama satu replika menjawab. Result menambah `desired_replicas`, `ready_replicas`, dan `replicas` berisi hasil tiap replika; field level atas mengikuti replika pertama yang ready, atau replika pertama bila tidak ada. |
| `RefreshRoute`, `ReconcileWorkload` | `running` berarti minimal satu replika berjalan. `cleanup_failed_candidate` hanya berlaku bila tidak ada replika yang berjalan, lalu menghapus semuanya. `restart_log_follower` menyalakan follower untuk setiap replika yang berjalan. |

`StopProject` dan `SleepProject` sengaja berbeda pada retensi: stop menghapus
container (namun bukan image, kecuali project dihapus dan API mengirim
`remove_images: true`), sedangkan sleep mempertahankan container supaya wake
tidak membutuhkan checkout atau build.

### Sleep dan wake

Route tidur memakai domain yang sama dengan route project dan penanda
kepemilikan `... deployment <id> (sleeping).`. Halaman default-nya meminta control
plane membangunkan project lewat endpoint publik, lalu memuat ulang sendiri selama
paling lama 2 menit sebelum menawarkan tombol "Coba lagi". Agent tidak tahu kenapa
project ditidurkan: API yang memilih halamannya lewat field `page`. Untuk sleep karena
sepi, API mengirim `waking` atau tidak mengirim apa pun. Untuk suspend admin, API
mengirim `unavailable`, sehingga halamannya statis dan tidak pernah meminta wake. API
tetap harus menolak permintaan wake untuk project yang di-suspend, karena node versi
lama mengabaikan `page`. `WakeProject` memulihkan route biasa dari halaman mana pun;
API yang memutuskan apakah wake boleh dikirim. Bentuk
route, aturan escape, dan perilaku bila halaman tidak bisa dibangun ada di
[Caddy Integration](CADDY_INTEGRATION.md#route-tidur-dan-counter-request).

Wake masuk lewat admission yang sama dengan deploy: kapasitas dicek dan
container di-start di bawah lock yang sama, sehingga wake dan deploy yang
bersamaan tidak bisa melewati `SAKALA_MAX_ACTIVE_CONTAINERS`. Bila wake sudah
menjalankan container tetapi aplikasinya tidak ready dalam batas start node atau
route-nya ditolak, Agent menghentikan container itu lagi tanpa menghapusnya,
route tidur tetap terpasang, dan command gagal dengan error aslinya (kegagalan
stop hanya dicatat sebagai peringatan di log operator).

Kapan sebuah project dianggap sepi ditentukan control plane dari
`metadata.workloads.traffic` di heartbeat. Agent tidak menidurkan project atas
inisiatif sendiri. Agent tidak membuat kebijakan retry/restart
otomatis; ia hanya menjalankan intent command yang sudah disetujui control plane.
`CleanupRuntime` menolak payload tanpa approval eksplisit, sementara penghapusan
route memverifikasi marker ownership Sakala beserta deployment ID. Command lama
tidak boleh menghapus route deployment baru pada project yang sama.

Permintaan batal dari API sampai lewat `cancel_requested` pada polling, dan memakai token yang sama dengan shutdown. Detailnya ada di [Sakala Agent API](AGENT_API.md#pembatalan-command).

Aktivasi route candidate adalah deployment commit point. Cancellation, deadline,
atau `409` pada report sebelum cutover (API tidak lagi menerima report command
itu) membatalkan deployment dan membersihkan candidate. Event yang tidak
terkirim karena API tidak terjangkau tidak membatalkannya; lihat
[Event and Log Payloads](AGENT_API.md#event-and-log-payloads). Setelah cutover berhasil, Agent memberi finalisasi committed deployment
grace maksimum 30 detik. Jika grace habis atau finalisasi gagal, Agent memakai
hasil yang disimpan saat cutover untuk mengirim `Complete` dengan
`finalization_deferred=true`. Control plane wajib mengirim `StopProject` untuk
deployment sebelumnya; reconciliation/GC Agent tidak menghapus superseded
container yang masih running secara otomatis. Kegagalan event
`deployment.runtime.ready` menjadi warning dan tidak boleh mengubah workload
yang sudah live menjadi `Failed`. Kegagalan `cleanup_previous` tetap memberi
kesempatan ready event dan log follower berjalan, lalu dipropagasikan sebagai
post-commit `runtime_error` agar repair signal tidak hilang.

State drain tidak hanya disimpan di memory process. Saat connected Agent
bootstrap, desired lifecycle dipulihkan dari control plane sebelum polling
command dimulai. Karena itu restart binary tidak boleh mengaktifkan node yang
masih `draining`, `drained`, atau `maintenance`.

`DrainNode` dan `ResumeNode` tidak memerlukan `project_id` atau `deployment_id`.

## Kelas scheduler

`DeployProject` dan lifecycle yang melakukan mutasi workload memakai pool
heavy yang dibatasi `SAKALA_MAX_CONCURRENT_COMMANDS`. `InspectProject`,
`HealthCheck`, `RefreshRoute`, `DrainNode`, dan `ResumeNode` memakai satu slot
lightweight terpisah. Dengan begitu build panjang tidak memblokir health check
atau maintenance read-only pada project lain. Semua command untuk project yang
sama tetap serial; command yang tidak memperoleh slot tetap `Pending` di
control plane untuk poll berikutnya.

`DrainNode` dan `ResumeNode` tetap boleh diproses ketika node sedang draining/drained
agar operator selalu memiliki jalur untuk melanjutkan service tanpa mematikan workload.

`WakeProject` juga memakai pool heavy, tetapi saat semua slot heavy terpakai,
misalnya oleh empat build, wake boleh memakai slot cadangan yang hanya untuk wake
(`SAKALA_RESERVED_WAKE_SLOTS`, default 1). Pengunjung menunggu wake, jadi wake tidak
boleh antre di belakang build. Wake tetap memegang project-nya seperti command lain,
jadi wake untuk project yang sedang dideploy tetap menunggu, dan admission container
di runtime tetap berlaku. Slot cadangan tidak berlaku saat node draining atau drained:
seperti command workload lain, `WakeProject` dibiarkan `Pending` selama itu
(`accepts_workload_commands()`), dan hanya `DrainNode` serta `ResumeNode` yang diproses.

## Command Types

```txt
InspectProject
DeployProject
RestartProject
StopProject
SleepProject
WakeProject
HealthCheck
RefreshRoute
ReconcileWorkload
CleanupRuntime
DrainNode
ResumeNode
```
