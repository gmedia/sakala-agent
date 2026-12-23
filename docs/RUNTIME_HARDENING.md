# Runtime Hardening v1

Phase 9 menambah guard untuk pilot terbatas tanpa menganggap Docker host sebagai sandbox multi-tenant yang sempurna.

## Ownership Policy

```txt
sakala-api
  plan dan entitlement
  max project per user/workspace
  allowed active deployment
  admin stop/suspend decision
  requested resource profile

sakala-agent
  enforce command resource profile
  hard maximum dan capacity guard node
  process/build deadline
  detect actual orphaned container
  report requested/applied resource dan failure code
```

Agent tidak mengetahui plan berbayar, membership, atau kuota workspace. Jika user memperoleh resource lebih besar, API menghitung profile baru dan mengirim command redeploy. Replacement container memakai profile baru; route hanya berpindah setelah health check berhasil.

## Timeout dan Cancellation

- `SAKALA_BUILD_TIMEOUT_SECONDS` membatasi keseluruhan builder operation.
- `SAKALA_COMMAND_TIMEOUT_SECONDS` membatasi lifecycle runtime setelah command diklaim.
- Setiap subprocess juga memakai deadline command sebagai fallback.
- Child dijalankan sebagai process-group leader pada Unix. Timeout, reporting error, task cancellation, atau shutdown menjatuhkan seluruh process group.
- Shutdown lebih dulu membatalkan token semua command aktif, memberi waktu `SAKALA_SHUTDOWN_GRACE_SECONDS` agar candidate/workspace dibersihkan dan failure kritis dikirim, lalu hanya meng-abort task yang masih tersisa.
- Cancellation dikirim sebagai `runtime_cancelled`; timeout tetap memakai `runtime_timeout`. Build, container, health, routing, capacity, dan filesystem memiliki code terpisah.

Build timeout harus lebih pendek daripada command timeout agar runtime sempat menjalankan cleanup dan mengirim failure status.

## Continuous Workload Health

Saat deploy, route hanya aktif setelah `DockerHealthChecker` membuktikan aplikasi
menjawab HTTP pada port-nya. Detail probe ada di
[Docker Runtime](DOCKER_RUNTIME.md#readiness). Setelah deploy selesai, worker
health lokal menjalankan snapshot batch setiap
`SAKALA_RUNTIME_HEALTH_INTERVAL_SECONDS` (default 30 detik) terhadap container
aktif dengan label `dev.sakala.managed=true` dan identity project/deployment
yang valid.

Snapshot ini membaca status Docker saja dan tidak mem-probe HTTP. Ia membedakan
`healthy/running`, `health: starting`, `unhealthy`, dan `Restarting`. State
terakhir disimpan hanya di memori Agent; perubahan saja yang dicatat pada log
terstruktur beserta container, project, deployment, status, dan alasan aman.
Pengecekan mendapat jitter deterministik dari agent ID dan satu query batch per
interval. Tidak ada environment atau secret container yang dibaca.

`docker ps` tanpa `--all` tetap memuat container `Restarting`, yang merupakan
wujud crash di bawah policy `--restart unless-stopped`. Heartbeat melaporkan
container itu ke control plane lewat `workloads.crashed_details`. Setelah minimal 3
restart, Agent terus melaporkannya sampai ia bertahan hidup 5 menit. Restart yang lebih
sedikit dan berakhir dengan aplikasi berjalan hanya dicatat pada log operator. Container
`Exited` sengaja tidak dianggap crash, karena stop dan sleep juga berakhir di sana
dengan exit code apa pun. Semantik lengkapnya ada di
[Sakala Agent API](AGENT_API.md#heartbeat-payload).

### Pemulihan replika

Di bawah `--restart unless-stopped`, Docker menyalakan lagi replika yang crash atau
di-kill karena kehabisan memory, tetapi tidak replika yang dihentikan dengan
`docker stop` atau `docker kill`. Replika seperti itu tetap `exited` (misalnya
`Exited (137)`), dan sebelum fitur ini baru kembali pada deploy berikutnya. Pada
Docker 29.9.3 sudah dicek: container yang di-`docker kill` tetap `exited` dengan
`RestartCount` 0, sedangkan container yang kena OOM kill langsung `restarting`.

Setelah snapshot, setiap interval health worker yang sama menjalankan satu putaran
pemulihan: satu listing `docker ps --all` untuk seluruh container Sakala, lalu
`docker start` untuk replika yang memenuhi syarat. Container, image, environment,
resource, dan label yang dipakai tetap milik replika itu; tidak ada build ulang. Satu
replika memenuhi syarat bila semua hal ini benar:

- Statusnya `Exited`. Replika `Restarting` sedang ditangani Docker, sedangkan
  `Created` dan `Dead` adalah sisa yang tidak bisa dibantu `docker start`.
- Deployment-nya masih melayani: minimal satu replika lain berstatus `Up`, dan itu
  satu-satunya deployment project tersebut yang punya replika `Up`. Project yang
  sedang tidur (tidak ada replika yang `Up`), deployment satu replika yang
  container-nya berhenti, dan project yang sedang deploy bergulir (dua deployment
  `Up`) tidak disentuh.
- Tidak ada command yang sedang berjalan untuk project itu. Setiap command project
  (deploy, restart, stop, sleep, wake, health check, refresh route, reconcile)
  memegang kunci per project di runtime, dan pemulihan hanya mengambil kunci yang
  bebas. Sebaliknya, command menunggu sampai pemulihan project-nya selesai. Status
  replika dibaca ulang setelah kunci didapat, jadi sleep yang baru selesai tidak
  pernah dibatalkan oleh pemulihan.
- Node masih punya kapasitas. Pemeriksaannya sama dengan deploy dan wake:
  container berjalan milik project lain ditambah semua replika deployment itu tidak
  boleh melebihi `SAKALA_MAX_ACTIVE_CONTAINERS`. Deployment itu sudah diterima
  dengan seluruh replikanya, jadi pemeriksaan ini hanya menolak bila project lain
  mengambil slot yang dilepas replika tadi.

Setiap replika mendapat paling banyak 5 kali start. Start pertama langsung pada
putaran yang menemukannya, berikutnya setelah jeda 30, 60, 120, lalu 240 detik
(berlipat dua, paling lama 300 detik). Karena putaran berjalan per
`SAKALA_RUNTIME_HEALTH_INTERVAL_SECONDS`, jeda nyata dibulatkan ke atas ke interval
itu. Replika yang bertahan `Up` selama 5 menit (jendela stabil yang sama dengan
laporan crash) mulai dari hitungan nol lagi. Start yang ditolak karena kapasitas
atau gagal di Docker juga dihitung. Setelah start kelima, Agent berhenti mencoba
dan mencatat `WARN` "replica keeps stopping"; heartbeat tetap melaporkan `ready`
di bawah `desired`, dan replika itu kembali lewat deploy ulang atau `RestartProject`.
Hitungan disimpan di memori, jadi restart Agent memberi satu putaran percobaan lagi.

Agent mencatat `INFO` "restoring a stopped replica of a serving deployment" untuk
setiap start, dan `WARN` bila start gagal. Route tidak ditulis ulang, karena sudah
memuat semua replika. Caddy kembali mengirim request ke replika itu setelah
`fail_duration` (10 detik) sejak kegagalan terakhirnya lewat. Pada uji Docker nyata,
replika yang di-`docker kill` kembali menerima request 10,5 dan 11,7 detik (dua
run) setelah putaran pemulihan, tanpa satu request pun gagal.

Batasan yang disengaja:

- **Container replika yang hilang** (misalnya dihapus dengan `docker rm`) tidak
  dibuat ulang. Agent tidak menyimpan salinan environment deployment untuk
  membuatnya, dan menyalinnya dari replika lain berarti menulis ulang secret ke
  disk di luar alur deploy. Agent mencatat `WARN` sekali per replika, dan replika
  itu kembali pada deploy berikutnya.
- **Deployment satu replika** tidak dipulihkan, karena container yang berhenti tidak
  bisa dibedakan dari project yang tidur. Perilakunya sama seperti sebelumnya:
  control plane yang memutuskan lewat heartbeat dan `ReconcileWorkload`.
- **Log follower** replika yang dipulihkan dipasang ulang oleh putaran worker yang
  sama, sesudah pemulihan, seperti container lain yang berjalan tanpa follower.
  Lihat [Follower yang hilang](AGENT_API.md#follower-yang-hilang).

Worker ini **tidak** melakukan restart otomatis, dan Agent tidak memutuskan
recovery. Docker sendiri yang terus me-restart container yang crash sesuai policy.
Keputusan produk atas laporan itu berada di `sakala-api`.

## Runtime Log Lifecycle

Setelah candidate sehat, route aktif, dan startup log terkirim, runtime memulai follower `docker logs --follow --timestamps --tail 0`. Follower berjalan sebagai task milik `DockerContainerEngine`, sehingga bukan task yang terlepas dari lifecycle agent. Saat shutdown, seluruh task follower dibatalkan dan process group subprocess dihentikan sebelum binary keluar.

Seluruh baris follower tetap melewati redaction core. Tanpa `log_bounds.runtime_max_bytes_per_day` follower deployment memakai reporter deployment yang sama; dengan field itu setiap follower mendapat reporter sendiri. Kegagalan reporting menghentikan reporter follower itu dengan warning operator. Follower yang berhenti karena container-nya berhenti dipasang lagi oleh worker kesehatan runtime, membaca tepat setelah baris terakhir yang sudah diteruskan (lihat [Follower yang hilang](AGENT_API.md#follower-yang-hilang)). Resume setelah restart Agent tetap `--tail 0`.

## Capacity Guard

`SAKALA_MAX_ACTIVE_CONTAINERS` adalah hard admission guard untuk project aktif pada steady state. Agent melakukan pemeriksaan awal dan pemeriksaan authoritative yang di-serialize tepat sebelum `docker run`, sehingga deployment project baru yang concurrent tidak dapat melewati batas. Redeploy project aktif mengizinkan satu candidate surge sementara untuk cutover sehat, lalu container lama dihentikan dan dihapus. Container [release command](DOCKER_RUNTIME.md#release-command) diterima dengan pemeriksaan yang sama sebelum replika, dan selama berjalan dihitung satu slot oleh project lain. Container [worker](DOCKER_RUNTIME.md#proses-worker) dihitung seperti replika, dan container [job](DOCKER_RUNTIME.md#job) diterima sebagai satu container tambahan yang dihitung oleh semua project, termasuk project-nya sendiri.

Route activation adalah commit point. Sebelum titik ini cancellation/error
mempertahankan deployment lama dan membersihkan candidate. Setelah titik ini,
traffic sudah berpindah sehingga cancellation atau reporting failure tidak lagi
mengubah hasil runtime menjadi gagal. Finalisasi cleanup/log follower memiliki
grace 30 detik; ketika grace habis, hasil cutover tetap dilaporkan sukses dan
result membawa `finalization_deferred=true`. Control plane wajib menargetkan
deployment sebelumnya dengan `StopProject`; local reconciliation/GC tidak
menghapus superseded container yang masih running tanpa desired-state command.

Guard ini bukan aggregate scheduler dan belum menghitung total memory/CPU reservation. Penempatan lintas node tetap pekerjaan control plane setelah MVP.

Perubahan resource user dilakukan melalui redeploy dengan payload resource baru. Agent tidak memakai `docker update` untuk mengubah container aktif secara diam-diam karena deployment harus tetap memiliki desired state, applied state, image, health check, dan route cutover yang dapat diaudit.

## Orphan Detection

Saat startup, Docker executor memindai container dengan label `dev.sakala.managed=true`. Container ditandai orphan bila:

- identity label project/deployment hilang atau invalid; atau
- status container `Created`, `Exited`, atau `Dead`.

Phase 9 hanya melaporkan warning. Auto-removal sengaja tidak dilakukan karena agent belum memiliki desired-state snapshot dari API; menghapus berdasarkan observasi host saja berisiko menghapus workload yang masih dibutuhkan.

Workspace checkout berbeda: saat startup, agent dapat menghapus direktori terbengkalai yang namanya tepat UUID command Sakala dan umurnya melewati `SAKALA_WORKSPACE_GC_MAX_AGE_SECONDS`. GC tidak mengikuti symlink, tidak menyentuh nama lain, dan tidak dijalankan saat command aktif diproses.

Setelah reconciliation, aplikasi Agent juga mengambil snapshot health sekali untuk
seluruh workload aktif yang ditemukan. Workload tidak ready dicatat dengan
container/project/deployment/status/reason yang aman. Ini memberi operator
verifikasi ringan segera setelah restart tanpa menunggu interval health worker;
Agent tetap tidak menjalankan restart otomatis atau mutasi recovery.

Probe host heartbeat dimiliki adapter runtime dan memakai `ProcessRunner` dengan
deadline dua detik, process group termination, serta child reaping. Versi Git,
Versi Git, Docker, Buildx, dan Railpack di-cache sekali sebagai metadata. Status
operasional tidak berasal dari cache tersebut: setiap heartbeat memeriksa ulang
Docker daemon, container Caddy, network runtime, dan kemampuan menulis workspace.
Probe kapasitas, health runtime, `df`, dan `du` juga dibatasi agar satu command
host yang macet tidak menahan heartbeat maupun shutdown tanpa batas. Core hanya
memanggil port runtime.

Heartbeat `active` hanya menjadi `ready` ketika telemetry, capacity, health
snapshot, dependency runtime, dan disk guard operasional. Probe failure atau
critical disk pressure menghasilkan status `degraded`; lifecycle
draining/drained/maintenance tetap memiliki status khususnya sendiri.

Container yang dibuat oleh Agent revision lama mungkin belum memiliki label
domain, port, command ID, atau batas log yang dibutuhkan recovery modern. Agent
tetap menginventaris container tersebut dan melaporkan `compatibility_issues`
di heartbeat tanpa menggagalkan recovery workload lain. Container itu tidak
dipasangi log follower baru; operator harus melakukan redeploy untuk menulis
label canonical lengkap.

Sebelum checkout deployment baru, Agent juga membaca free space filesystem
workspace dengan `df -Pk`. Bila jumlahnya di bawah
`SAKALA_MIN_WORKSPACE_FREE_MB`, command gagal dengan
`runtime_disk_pressure` sebelum Git atau builder dimulai. Guard ini tidak
menjalankan `docker image prune -a` atau cleanup host generik; keputusan
retention dan pembersihan artifact lama tetap harus Sakala-owned.

## Cookie host-only di route project

Setiap route project yang ditulis Agent menghapus atribut `Domain` dari setiap header
`Set-Cookie` yang dikirim aplikasi, sehingga semua cookie dari server aplikasi menjadi
host-only, artinya browser hanya mengirimnya kembali ke host yang persis sama.

Alasannya, project dilayani sebagai `<slug>.sakala.app` dan `<slug>.staging.sakala.app`.
Selama `sakala.app` belum masuk [Public Suffix List](https://publicsuffix.org/) (PSL),
browser menganggap semua subdomain itu satu site. Aplikasi A bisa mengirim
`Set-Cookie: session=x; Domain=sakala.app`, lalu browser mengirim cookie itu juga ke
aplikasi B. Ini disebut cookie tossing: aplikasi milik satu mahasiswa bisa menanam cookie
sesi di aplikasi mahasiswa lain (session fixation) atau menimpa cookie-nya.

Route project memakai baris ini di dalam blok `reverse_proxy`, baik untuk satu replika
maupun beberapa:

```caddyfile
header_down Set-Cookie "(?i);\s*domain\s*=[^;]*" ""
```

Caddy 2.11.3 menjalankan penggantian regex ini pada setiap nilai header `Set-Cookie`
secara terpisah (`modules/caddyhttp/headers/headers.go`), dengan regex Go (RE2), jadi
`(?i)` membuatnya tidak peka huruf besar-kecil. Pola hanya cocok dengan `;` diikuti nama
atribut `Domain`, spasi opsional, `=`, dan nilainya sampai `;` berikutnya atau akhir
header. Akibatnya:

- `a=1; Domain=sakala.app; Path=/; HttpOnly` menjadi `a=1; Path=/; HttpOnly`;
- `b=2; domain=.Sakala.App; Secure` menjadi `b=2; Secure`;
- nilai atau nama cookie yang memuat kata domain, misalnya `pref=domain%3Dx; Path=/` atau
  `domain=5; Path=/`, tidak berubah, karena tidak didahului `;`;
- atribut lain seperti `Expires`, `Max-Age`, `SameSite`, dan `Secure` tetap utuh.

Karena setiap project hanya punya satu host tanpa subdomain di bawahnya, cookie host-only
berperilaku sama dengan cookie `Domain=<slug>.sakala.app` bagi aplikasi itu sendiri. Pola
dan header disimpan sebagai konstanta `COOKIE_DOMAIN_ATTRIBUTE_PATTERN` dan
`SET_COOKIE_HEADER` di `crates/sakala-agent-runtime/src/routing/caddy_file.rs`. Route tidur
dan halaman project tidak tersedia tidak meneruskan respons aplikasi, jadi tidak memakai
baris ini. Sakala Edge meneruskan respons router node apa adanya, jadi cookie yang lewat
Edge sudah diproses di node.

Batasnya:

- Cookie yang ditulis JavaScript di browser lewat `document.cookie` tidak lewat router,
  jadi tidak tertangani. Script di aplikasi A tetap bisa menulis cookie dengan
  `domain=sakala.app`.
- Perbaikan sebenarnya adalah memasukkan `sakala.app` ke PSL. Setelah itu browser
  menolak cookie `Domain=sakala.app` dari subdomain mana pun. Baris ini tetap aman
  dipertahankan sesudahnya sebagai lapisan tambahan.
- Route hanya ditulis ulang saat deploy, `RestartProject`, `WakeProject`, `RefreshRoute`,
  atau aksi reconcile `restore_route`. Restart Agent tidak menulis ulang route, jadi
  route yang sudah ada di node mendapat baris ini setelah salah satu command itu
  dijalankan untuk project tersebut.

Uji Docker nyata dengan `caddy:2.11.3-alpine` dan aplikasi BusyBox yang mengirim sembilan
header `Set-Cookie` memastikan klien menerima cookie yang sama tanpa atribut `Domain`,
untuk route satu replika dan route dua replika:

```bash
cargo test -p sakala-agent-runtime --test cookie_domain_smoke_test -- --ignored --nocapture
```

## Salinan situs statis

Situs statis yang disajikan router tanpa container (lihat
[Agent API](AGENT_API.md#situs-statis-tanpa-container)) berasal dari image yang dibangun
project, jadi setiap nama, tipe, mode, dan pemilik di dalamnya tidak dipercaya. Agent
tidak pernah menjalankan image itu dan tidak pernah memakai `docker cp` ke host atau
`unpack` milik crate `tar`:

- Image dibaca lewat container yang dibuat dengan `--network none`, tidak pernah
  dijalankan, berlabel `dev.sakala.role`, dan dihapus setelah salinan.
- Arsip dari `docker cp <container>:<root>/. -` dibaca entri per entri dengan crate
  `tar` (tanpa fitur `xattr`). Hanya file biasa dan direktori yang ditulis. Symlink,
  hard link, device, FIFO, sparse, header global PAX, dan tipe lain membuat seluruh situs
  kembali menjadi container (`unsupported_entry`), begitu juga path absolut, `..`, nama
  non-UTF-8, dan nama yang muncul dua kali.
- Path hanya boleh berisi komponen biasa, ditulis di bawah folder `.partial-<uuid>` baru
  yang dibuat Agent sendiri. Karena Agent tidak pernah membuat symlink, tidak ada jalan
  keluar dari folder itu. File dibuka dengan `create_new`.
- Mode file selalu `0644` dan direktori `0755`, diset ulang setelah dibuat supaya umask
  tidak mempersempitnya; pemilik adalah user Agent, dan atribut tambahan dari arsip
  diabaikan. Waktu modifikasi diambil dari arsip, supaya `Last-Modified` dan `ETag` sama
  dengan di container.
- Isi `.git` dan `.env*` di kedalaman mana pun tidak pernah ditulis: setiap file seperti
  itu menjadi file kosong bernama sama, yang disembunyikan route (`hide .git .env*`).
  Namanya harus tetap ada karena `try_files` melihatnya sebelum `hide`; tanpa nama itu
  SPA menjawab `/.env` dengan halaman index (200), sedangkan di container jawabannya
  404. Beda ini ditemukan smoke test.
- Ukuran file dijumlahkan dari header sebelum ditulis dan setiap file dibaca paling
  banyak sebesar header-nya; batasnya `SAKALA_STATIC_FILES_MAX_MB` dan
  `SAKALA_STATIC_FILES_MAX_ENTRIES`. Arsip yang terpotong gagal, bukan menjadi situs
  pendek, dan `docker cp` yang gagal setelah arsip habis juga menggagalkan salinan.
- Seluruh salinan dibatasi 180 detik. Folder parsial dihapus bila salinan gagal atau
  dibatalkan.
- Root yang disalin harus ada di `/app` image dan diambil dari Caddyfile yang identik
  dengan template Railpack, tidak pernah dari payload.

Router me-mount folder itu read-only dan tidak memegang secret. Setiap situs tetap
dilayani di host-nya sendiri, jadi aturan cookie host-only di bawah tidak berubah:
situs statis tidak mengirim `Set-Cookie` dari server, dan risiko cookie dari JavaScript
di `.sakala.app` sama seperti sebelumnya sampai domain itu masuk PSL. Risiko baru: CPU
router kini dipakai bersama semua situs statis node; batas ukuran dan penghitung request
per host adalah mitigasinya.

## Egress workload

Agent tidak memfilter lalu lintas keluar workload. Filternya dipasang di host oleh
`sakala-deployment` (`scripts/egress-firewall.sh`, unit `sakala-egress-firewall`),
karena aturannya bergantung pada jaringan node, bukan pada command. Detail pemasangan,
audit mode, dan rollback ada di README `sakala-deployment`, bagian "Restricting
workload egress".

Tanpa filter, container workload dan container release bisa menjangkau semua yang
dijangkau node. Di staging sebelum filter dipasang (2026-11-19), container `runsc` di
network project bisa membuka SSH node lewat gateway bridge maupun IP publik, dan
tersambung ke SMTP port 25 di internet. Di production, control plane berada di LAN
privat yang sama dengan runtime node.

Kebijakan yang berlaku untuk lalu lintas dari workload dan release:

| Tujuan | Hasil |
| --- | --- |
| Balasan koneksi yang dibuka pihak lain (Caddy, Edge, probe Agent) | diizinkan |
| Network project-nya sendiri: deployment lain saat redeploy, router | diizinkan |
| Internet publik di port apa pun selain TCP 25, termasuk DNS ke `SAKALA_CONTAINER_DNS` | diizinkan |
| IP publik platform dan node sendiri di TCP 80/443 dan UDP 443 | diizinkan, supaya aplikasi bisa memanggil URL publiknya sendiri |
| IP publik platform dan node sendiri di port lain, misalnya SSH | ditolak |
| Rentang privat, CGNAT, loopback, link-local termasuk metadata cloud, multicast, rentang reserved | ditolak |
| TCP 25 ke mana pun, dan semua IPv6 di luar bridge-nya | ditolak |

Penolakan langsung mengembalikan TCP reset atau ICMP *administratively prohibited*,
jadi aplikasi menerima error koneksi dalam puluhan milidetik, bukan menunggu timeout.

Hubungannya dengan Agent:

- Filter mengenali workload dari interface bridge. Setiap network bridge (`br-<id>`)
  dihitung workload, kecuali `sakala-runtime` dan `sakala-railpack`. Network
  `sakala-project-<id>` yang dibuat Agent setelah filter terpasang langsung tercakup
  tanpa perubahan Agent, jadi pencocokan ini gagal tertutup. Mengganti nama atau
  driver network project, atau menaruh workload di network yang dikecualikan, berarti
  mengubah cakupan filter. Perubahan seperti itu harus disertai perubahan di
  `sakala-deployment`.
- Build lewat BuildKit bawaan dockerd berjalan di bridge default `docker0` dan tidak
  tercakup. Sandbox Railpack di `sakala-railpack` dikecualikan, jadi unduhan
  dependency tetap jalan.
- Container release memakai network project, jadi tunduk pada kebijakan yang sama.
  Database eksternal di internet publik tetap terjangkau. Database di alamat privat
  tidak terjangkau, kecuali operator menambahkannya ke `SAKALA_EGRESS_ALLOWED_CIDRS`.
- Probe readiness (`docker exec <caddy> wget`), wake, sleep, dan metrik Caddy tidak
  terpengaruh. Probe berjalan di dalam bridge yang sama, dan endpoint admin Caddy
  hanya diakses lewat `docker exec`.
- gVisor mengirim paket workload lewat veth dan bridge yang sama dengan `runc`, jadi
  aturan host berlaku untuk keduanya. Hal ini terlihat di log kernel, dengan
  `PHYSIN=veth...` pada paket yang ditolak dari container `runsc`.
- Router (`sakala-caddy`) dikecualikan lewat `sakala-runtime`. Tanpa prioritas gateway,
  Docker memilih salah satu network project sebagai default route router dan memasang
  port publish router di network itu, sehingga koneksi loopback dari Caddy host datang
  dari gateway network project yang berganti-ganti. Karena itu sakala-deployment
  menyambungkan `sakala-runtime` dengan `gw_priority: 100` (Docker Engine 28 ke atas):
  port publish dan default route router tetap di `sakala-runtime`, dan alamat asal Edge
  stabil untuk `trusted_proxies`. Lihat
  [Alamat klien dan header forwarded](CADDY_INTEGRATION.md#alamat-klien-dan-header-forwarded).

Yang diuji di staging pada 2026-11-19 (Docker 29.5.2, `runsc` systrap): HTTPS dan DNS
publik berjalan; SSH node, alamat privat, `169.254.169.254`, container project lain,
dan SMTP 25 ditolak; URL publik project tetap 200 dari dalam workload; project yang
tidur bisa dibangunkan; build dan deploy project baru berhasil; release command
menjangkau Postgres publik di 5432 dan ditolak ke `10.0.0.1:5432`;
`systemctl restart docker` tidak menghapus aturan; rollback mengembalikan keadaan
semula.

Yang tidak dibatasi: laju koneksi baru per workload, dan penyalahgunaan tujuan publik
di port yang diizinkan, seperti scanning, flood, atau spam HTTP. Pola seperti itu bisa
dilihat lewat [`sakala-egress-watch`](EGRESS_WATCH.md), yang menghitung koneksi keluar per
container tanpa memblokirnya.

## Host database

Hardening instance PostgreSQL terkelola (runc, `pg_hba` hanya `hostssl` dengan SCRAM
dari IP runtime node, batas memori, `max_connections`) dan yang ditegakkan Agent per
database tenant ada di [Database Host](DATABASE_HOST.md).

## Isolation Decision

Maintainer memutuskan runtime node memakai Docker rootful dengan `runsc`, dengan alasan dan pembuktian di [gVisor](#gvisor). Untuk workload publik tidak tepercaya, target berikutnya adalah isolated builder yang terpisah dari runtime daemon, karena `runsc` hanya berlaku pada workload. Rootless mode sendiri mengurangi privilege, tetapi tidak menggantikan tenant isolation, network policy, cache isolation, dan secret boundary. Pembatasan lalu lintas keluar workload dijelaskan di [Egress workload](#egress-workload).

## Batas versi dan riset isolasi lanjut

Node pilot harus memakai Docker Engine dengan Docker Buildx yang tersedia melalui
`docker buildx version`, serta Railpack CLI yang kompatibel dengan frontend yang
dipin pada `SAKALA_RAILPACK_FRONTEND`. Agent tidak mengklaim kompatibilitas untuk
versi dependency yang tidak lolos preflight; versi aktual dicatat oleh preflight
operator dan harus diuji bersama image frontend sebelum upgrade node.

Pilihan berikut telah dievaluasi sebagai arah hardening, bukan fitur yang
diaktifkan diam-diam oleh Agent v1:

- **Rootless Docker/BuildKit:** mengurangi privilege daemon, namun memerlukan
  validasi storage, networking, dan cache pada node khusus.
- **User namespaces serta seccomp/AppArmor:** pertahanan tambahan yang perlu
  profile workload dan verifikasi kompatibilitas aplikasi sebelum diwajibkan.
- **gVisor:** arah yang dipilih untuk runtime node, lihat [gVisor](#gvisor). Fitur
  sudah siap, tetapi belum diaktifkan di production.
- **containerd:** kandidat backend runtime terpisah; kontrak `RuntimeExecutor`
  sengaja tidak mengikat core ke Docker.
- **microVM/Firecracker:** kandidat isolasi paling kuat, tetapi bukan pengganti
  langsung Docker tanpa control plane, image, networking, dan observability
  model baru.

Sampai evaluasi tersebut selesai, Agent hanya mendukung node Docker khusus
dengan workload terkontrol; ia tidak mengiklankan salah satu mekanisme isolasi
lanjutan tersebut sebagai aktif, kecuali `metadata.runtime_dependencies.container_runtime`
pada heartbeat yang menyebut runtime konfigurasi node.

## gVisor

`SAKALA_CONTAINER_RUNTIME=runsc` menjalankan workload di gVisor, yaitu kernel
user-space yang menangani syscall aplikasi sehingga kode tenant tidak langsung
berhadapan dengan kernel host (ADR-014). Agent menambahkan `--runtime runsc` pada
`docker run` workload saja. Build tidak memakai runtime ini.

Bila Docker menolak runtime atau workload gagal di bawahnya, deployment gagal dengan
pesan dari Docker dan tidak dicoba ulang dengan runtime lain. Workload yang sudah
berjalan sebelum konfigurasi berubah tetap di runtime lamanya sampai di-redeploy.

### Keputusan: Docker rootful dengan `runsc`

Per 2026-11-06 maintainer memutuskan **runtime node memakai Docker rootful dengan
`runsc`**. Keputusan ini tercatat di ADR-014. Fiturnya sudah siap, tetapi belum
diaktifkan di production. Cara memindahkan node ada di README `sakala-deployment`.

Alasannya, di Docker rootless `runsc` hanya bisa berjalan dengan `--ignore-cgroups`,
dan dengan flag itu limit memory, CPU, dan PID per workload tidak berlaku. Hasil
pengujian pada model node (systemd, Docker rootless 29.9.3, cgroup v2 dengan
delegasi):

| Runtime | Hasil |
| --- | --- |
| `runc` | Limit berlaku: alokasi 512 MiB dalam limit 256 MiB berakhir exit 137 dan `OOMKilled=true`. |
| `runsc` tanpa flag tambahan | Gagal start: `creating container: systemd error: Permission denied`. |
| `runsc --systemd-cgroup` | Gagal start dengan pesan yang sama. |
| `runsc --rootless` | Gagal start: `Rootless mode not supported with "create"`. |
| `runsc --ignore-cgroups` | Berjalan, tetapi alokasi 512 MiB dalam limit 256 MiB berhasil, `--cpus 0.5` memakai 196% CPU, dan `--pids-limit 32` terlewati dengan 117 PID. |

Pada Docker rootful dengan `runsc` tanpa `--ignore-cgroups`, ketiga limit berlaku:
alokasi berlebih berakhir exit 137 dengan `OOMKilled=true`, `--cpus 0.5` terukur 50%
CPU, dan Agent melaporkan `runtime_app_out_of_memory` seperti biasa. Pembuktian di node
staging ada di tabel `systrap` di bawah.

Harga keputusan ini, daemon berjalan sebagai root, sehingga akses ke socket-nya setara
root. Batas isolasi utamanya menjadi gVisor, dan ADR-014 sudah memisahkan runtime node
dari control plane, jadi dampak itu terbatas pada node tersebut.

Alternatif yang ditolak adalah Docker rootless dengan `--ignore-cgroups`. Daemon memang
tetap tanpa root, tetapi satu tenant bisa menghabiskan memory dan CPU seluruh node. Limit
gabungan pada unit `docker.service` user bisa melindungi host, tetapi tidak melindungi
tenant satu sama lain, dan limit gabungan itu belum diuji.

Node yang masih rootless tetap didukung Agent selama masa pindah, tetapi tidak dengan
limit per workload di bawah `runsc`.
Agent tidak menyembunyikan kondisi ini. Preflight mencatat peringatan non-fatal
`container-runtime-limits`, dan heartbeat mengirim
`container_runtime_limits_enforced: false`. Nilai `applied_resources` pada hasil
deployment tetap menyebut limit yang diminta, jadi control plane perlu membaca
field itu sebelum menjanjikan limit kepada user.

### Hal lain yang berubah di bawah gVisor

| Hal | Yang terukur |
| --- | --- |
| Health probe | Berjalan. Probe dijalankan dari container Caddy dan menjangkau workload lewat nama di `sakala-runtime`. |
| Log, stop, restart, sleep, wake | Berjalan. `docker stop` mengirim SIGTERM ke aplikasi, dan `docker exec` juga berjalan. |
| Crash saat start | `runtime_app_crashed` beserta exit code dan log terakhir, sama seperti di runc. |
| DNS keluar | **Rusak tanpa konfigurasi.** DNS bawaan Docker di `127.0.0.11` berada di sisi host network stack gVisor, dan `--dns` tidak mengubahnya. Isi `SAKALA_CONTAINER_DNS`. Tanpa itu preflight mencatat peringatan `container-dns`. |
| Nama container lain dari dalam workload | Tidak ter-resolve, bahkan dengan `SAKALA_CONTAINER_DNS`. Workload Sakala tidak seharusnya memakai jalur ini. |
| Overhead memory | Proses Sentry, kernel user-space gVisor, ikut dihitung dalam limit. Aplikasi Node kecil gagal di 64 MiB dan berjalan di 128 MiB. |
| PID | Thread Sentry ikut dihitung. Aplikasi Node kecil memakai sekitar 50 PID di platform `ptrace`, jadi `--pids-limit 32` gagal. Angka untuk `systrap` belum terukur. |

Tabel di atas memakai platform `ptrace` di WSL2, karena `systrap` gagal di sana dengan
`failed to install seccomp notify rules: device or resource busy`. Masalah itu milik
WSL2.

Pengujian `systrap` dilakukan pada 2026-11-06 di node staging: VM KVM tanpa nested
virtualization, kernel 7.0, Docker rootful, cgroup v2, `runsc` release-20261102.0.

| Hal | Yang terukur |
| --- | --- |
| Limit memory | Alokasi 200 MB dalam limit 64 MiB berakhir exit 137. |
| Limit CPU | `--cpus 0.5` terukur sekitar 55%. |
| Limit PID | Berlaku, tetapi berbeda dari `runc`: 300 proses dalam `--pids-limit 64` membuat seluruh sandbox berhenti dengan exit 2, sedangkan di `runc` hanya `fork` yang gagal. Hasil ini disimpulkan dari container yang berhenti, tanpa pesan di log. |
| Aplikasi Node dan PHP kecil | Berjalan. Node memakai 23 MiB dan 31 PID dalam limit 128 MiB. `php -S` 8.4 memakai 26 MiB dan 31 PID dalam limit 256 MiB. |
| Jaringan | Terjangkau lewat nama di network bridge, `docker exec` berjalan, stop selesai dalam 2 detik. |
| DNS keluar | Berjalan tanpa konfigurasi tambahan di network bridge bawaan, berbeda dari hasil WSL2. |
| Waktu start | Setara `runc`, sekitar 4 detik pada node tersebut. |

Performa dan kompatibilitas Laravel, Express, serta Next.js yang diminta ADR-014
belum diukur.

### Sandbox Railpack dan build

Sandbox Railpack tetap memakai runtime default Docker, begitu juga build. Sandbox sebenarnya kandidat bagus untuk gVisor, karena menjalankan kode repository langsung di atas kernel host. Pada daemon rootful dengan `runsc`, `railpack info` di sandbox selesai dalam 2 detik selama `/etc/resolv.conf` di-mount seperti `SAKALA_CONTAINER_DNS`. Tanpa mount itu, Railpack menggantung sampai deadline karena DNS tidak terjangkau. Perubahan ini belum dibuat dan perlu keputusan sendiri. Selama masih ada node rootless, limit memory, CPU, dan PID sandbox di node itu akan ikut hilang.

### Memasang di node rootful

Ini jalur yang dipilih. `scripts/install-gvisor.sh` di `sakala-deployment` memasang rilis
resmi beserta `gvisor-bin/`, memeriksa checksum `.sha512`, mendaftarkan `runsc` dengan
`--platform=systrap` di `/etc/docker/daemon.json` tanpa menghapus key lain, dan me-reload
daemon. Setelah itu, pada konfigurasi Agent:

```dotenv
SAKALA_CONTAINER_RUNTIME=runsc
SAKALA_CONTAINER_DNS=1.1.1.1,8.8.8.8
```

### Memasang di node rootless

Hanya untuk node yang belum pindah, karena limit per workload tidak berlaku di sini.
Perintah ini mengikuti [panduan instalasi gVisor](https://gvisor.dev/docs/user_guide/install/).
Dokumentasi gVisor tidak membahas `daemon.json` rootless. Lokasi `~/.config/docker/daemon.json`
berasal dari [dokumentasi Docker rootless](https://docs.docker.com/engine/security/rootless/troubleshoot/),
dan `--config_file` serta `--ignore-cgroups` diuji pada model node.

```bash
# Sebagai user dengan sudo. gvisor-bin/ harus berada di samping runsc.
ARCH=$(uname -m)
URL=https://storage.googleapis.com/gvisor/releases/release/latest/${ARCH}
wget ${URL}/gvisor.tar.zstd ${URL}/gvisor.tar.zstd.sha512
sha512sum -c gvisor.tar.zstd.sha512
sudo tar --zstd -xf gvisor.tar.zstd -C /usr/local/bin

# Sebagai user yang menjalankan Docker rootless.
mkdir -p ~/.config/docker
runsc install --config_file="$HOME/.config/docker/daemon.json" --runtime runsc -- \
  --platform=systrap --ignore-cgroups
systemctl --user restart docker

# Cek. Baris pertama harus "Starting gVisor...".
docker run --rm --runtime runsc alpine:3.22 dmesg | head -1
docker info --format '{{range $n, $r := .Runtimes}}{{$n}}{{range $r.Args}} {{.}}{{end}}{{println}}{{end}}'
```

`runsc install` menimpa entri runtime bernama sama dan menyimpan file lama sebagai
`daemon.json~`. Setelah itu, pada konfigurasi Agent:

```dotenv
SAKALA_CONTAINER_RUNTIME=runsc
SAKALA_CONTAINER_DNS=1.1.1.1,8.8.8.8
```

Ubuntu 24.04 ke atas membatasi user namespace lewat AppArmor, menurut dokumentasi
Docker. Docker rootless yang sudah berjalan berarti pembatasan itu sudah ditangani untuk
RootlessKit, tetapi belum bisa dipastikan apakah `runsc` butuh profil sendiri. Kalau
`docker run --runtime runsc` gagal dengan pesan izin user namespace, itulah yang perlu
diperiksa.

### Yang wajib diuji di node sungguhan

1. `dmesg` dan `docker info` di atas, pada setiap node baru. `systrap` sudah terbukti di node
   staging dengan kernel 7.0.
2. Smoke test berikut, yang men-deploy aplikasi Node sungguhan dan memeriksa health,
   log, restart, sleep, wake, serta crash. Image `caddy:2.11.3-alpine` dan
   `node:24-alpine` harus sudah ada. Tambahkan `SAKALA_SMOKE_LIMITS_ENFORCED=1` hanya
   pada Docker rootful, karena test itu membiarkan proses tumbuh sampai ada yang
   menghentikannya.

   ```bash
   SAKALA_SMOKE_CONTAINER_RUNTIME=runsc \
     cargo test -p sakala-agent --test docker_smoke_test -- --ignored --nocapture a_workload_runs_under
   ```

3. DNS keluar dengan `SAKALA_CONTAINER_DNS`. Pada model node rootless, keluar ke internet
   gagal juga di `runc` karena jaringan bersarang, jadi DNS hanya terbukti di rootful.
4. Berapa PID dan memory minimum aplikasi pilot di `systrap`, untuk meninjau default
   `SAKALA_DEFAULT_CONTAINER_PIDS_LIMIT` dan `SAKALA_DEFAULT_CONTAINER_MEMORY_MB`.
