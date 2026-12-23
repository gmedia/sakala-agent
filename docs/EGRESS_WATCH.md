# Pemantau koneksi keluar

`sakala-egress-watch` menghitung koneksi keluar baru per container di runtime node, supaya control plane bisa melihat project yang memindai port atau membanjiri host lain. Agent membaca hitungannya dan melaporkannya sebagai [`workloads.egress`](AGENT_API.md#koneksi-keluar) di heartbeat. Pemantau ini tidak memblokir apa pun; pemblokiran adalah tugas [filter egress](RUNTIME_HARDENING.md#egress-workload) milik `sakala-deployment`.

Semuanya mati secara default. Laporan baru muncul kalau service-nya dipasang **dan** `SAKALA_EGRESS_SUMMARY_FILE` diisi di environment Agent.

## Cara kerja

```txt
kernel (conntrack) -> conntrack -E -e NEW -f ipv4 -> sakala-egress-watch -> summary.json -> sakala-agent -> heartbeat
```

Kernel mencatat setiap koneksi di tabel conntrack dan mengirim satu event `NEW` untuk setiap entri baru. `sakala-egress-watch` menjalankan `conntrack` (paket Ubuntu `conntrack`) sebagai proses anak, lalu menghitung event yang alamat asalnya berada di subnet bridge Docker (`br-*`). Setiap menit ia mengganti `/run/sakala-egress-watch/summary.json` secara atomik.

Ringkasan itu berisi, per alamat container, untuk 1 dan 10 menit terakhir: jumlah koneksi baru, jumlah alamat, port, dan pasangan alamat dan port tujuan yang berbeda, serta 5 port tujuan teratas. **Alamat tujuan tidak pernah ditulis**, baik ke file maupun ke log. Alamat itu hanya ada di memori proses selama paling lama 11 menit, untuk menghitung yang berbeda. Alamat container ada di file, tetapi tidak ikut ke heartbeat.

`docker0` tidak dipantau, jadi build lewat BuildKit tidak dihitung.

## Yang terlihat dan yang tidak

| Lalu lintas | Terlihat | Keterangan |
| --- | --- | --- |
| TCP dan UDP ke luar, ICMP | ya | Port tertutup dan host yang tidak menjawab juga terhitung. ICMP tidak punya port, dan satu ping berurutan memakai satu entri. |
| Alamat asal sebelum NAT | ya | Event membawa alamat container; alamat hasil masquerade hanya muncul di arah balasan. |
| Container gVisor (`runsc`) | ya | Paketnya keluar lewat veth yang sama. |
| DNS ke `SAKALA_CONTAINER_DNS` | ya | Tercatat sebagai port 53. Setiap lookup biasanya satu atau dua koneksi. |
| DNS yang diteruskan Docker lewat resolver milik host | tidak | Yang bertanya ke luar adalah dockerd, dari namespace host. |
| Koneksi yang ditolak filter egress | **tidak** | Entri conntrack baru ada setelah paket pertama lolos filter. Lihat [Batas](#batas). |
| Antar-container di network yang sama | tidak dihitung | Disengaja: router dan deployment lain di project yang sama bukan tujuan luar. |
| Ke container project lain | tidak | Sudah ditolak isolasi Docker. |
| Balasan, dan koneksi yang masuk ke container | tidak | Balasan memakai entri yang sama; koneksi masuk berasal dari alamat lain. |
| IPv6 | tidak | Network project tidak punya IPv6, dan filter egress menolaknya. |

Yang dihitung adalah koneksi baru, bukan paket. Banjir UDP ke satu alamat dan port dari satu socket hanya satu koneksi.

## Supaya tidak salah menuduh

Docker memberikan alamat container yang berhenti kepada container berikutnya. Ringkasan karena itu menyertakan `first_seen_at`, waktu koneksi pertama alamat itu di setiap jendela, dan Agent membandingkannya dengan inventaris Docker:

- **Project** disebut hanya bila network project itu dibuat paling sedikit 10 detik sebelum koneksi pertama. Satu network hanya milik satu project dan tetap ada selama project tidur, jadi semua alamat di dalamnya pasti milik project itu, container mana pun yang memegangnya.
- **Deployment, replika, dan proses** disebut hanya bila container yang memegang alamat itu juga sudah berjalan paling sedikit 10 detik sebelum koneksi pertama. Bila tidak, item hanya menyebut project, dengan `deployment_id` dan `replica` bernilai `null`. Hal yang sama berlaku untuk container job, release, dan container yang sudah hilang.
- **Angka 10 menit** dikirim `null` bila network project lebih muda dari koneksi pertama di jendela itu, karena sebagian angkanya bisa milik pemakai alamat sebelumnya.
- Sepuluh detik itu memberi waktu untuk event yang masih antre di buffer, karena waktunya dicatat saat dibaca. Akibatnya, project yang network-nya baru dibuat bisa tidak bernama di menit pertamanya, dan angka 10 menitnya bisa `null` selama 10 menit pertama. Hitungan per menitnya tetap terkirim sejak menit kedua.
- Network project berlabel agent lain, misalnya setelah `SAKALA_AGENT_ID` diganti, juga dianggap tidak pasti.
- Yang tidak pasti masuk `node.unattributed_new_conns` dan tidak pernah dibebankan ke project.
- Router dan container platform lain tidak dilaporkan.

Container dengan capability `NET_RAW` bisa memalsukan alamat asal. Workload Sakala tidak memilikinya: Agent menjalankannya dengan `--cap-drop ALL` tanpa menambahkan `NET_RAW`. Container lain yang dijalankan operator di node dengan capability bawaan Docker bisa, jadi jangan menaruh container tidak tepercaya di luar Agent.

## Bila ada yang rusak

| Kejadian | Akibat |
| --- | --- |
| `conntrack` mati, atau belum terpasang | Dijalankan lagi setelah 1 detik, lalu berlipat dua sampai 30 detik. `observed_seconds` turun di bawah 60, jadi celahnya terlihat. |
| Buffer event penuh (`ENOBUFS`) | `conntrack` lanjut membaca. Jumlah event yang hilang dibaca dari kernel (`Drops` di `/proc/net/netlink`) dan dilaporkan sebagai `lost_events`; `null` berarti jumlahnya tidak bisa dibaca. |
| Tabel conntrack penuh | Koneksi baru ditolak kernel tanpa event. Jumlahnya, dari `conntrack -S`, dilaporkan sebagai `node.refused_new_conns`, di samping `conntrack_entries` dan `conntrack_max`. Network namespace container punya tabel sendiri dengan batas yang sama; yang ditolak di sana tidak pernah sampai ke node dan tidak terhitung. |
| Docker restart | Pemantau tidak bergantung pada Docker dan terus menghitung. Alamat container bisa berganti; aturan di atas yang menjaganya. |
| Satu container memindai terus | Per alamat dan menit dicatat paling banyak 2.048 pasangan dan 2.048 port; sisanya hanya dihitung jumlahnya, dan `distinct_capped` menjadi `true`. Paling banyak 256 alamat container; koneksi dari alamat di atas itu masuk `untracked_new_conns`. |
| `summary.json` tidak ada, terpotong, lebih tua dari 150 detik, versinya lain, atau angkanya bertentangan | Heartbeat tetap terkirim tanpa `workloads.egress`. Agent mencatat satu WARN per rentetan kegagalan. |
| Docker tidak menjawab saat Agent mencocokkan alamat | Sama seperti di atas, dan ringkasan yang sama dicoba lagi di heartbeat berikutnya. |
| Jam node mundur lebih dari 0,5 detik | Hitungan yang ada dibuang, karena umurnya tidak bisa dipercaya lagi. |

## Memasang

Butuh Docker rootful. Bridge milik Docker rootless berada di network namespace lain, jadi pemantau di host tidak melihatnya.

1. Pasang `conntrack` dari paket distribusi, dan `sakala-egress-watch-linux-x86_64` dari rilis Agent sebagai `/opt/sakala/bin/sakala-egress-watch`.
2. Pasang [contoh unit](../examples/egress-watch/sakala-egress-watch.service) sebagai `/etc/systemd/system/sakala-egress-watch.service`, lalu `systemctl enable --now sakala-egress-watch`.
3. Setelah semenit, periksa `jq . /run/sakala-egress-watch/summary.json`: `observed_seconds` harus 60 dan `lost_events` 0.
4. Isi `SAKALA_EGRESS_SUMMARY_FILE=/run/sakala-egress-watch/summary.json` di environment Agent dan restart Agent. Jangan lakukan ini sebelum API mengenal `workloads.egress`: API yang belum mengenalnya menyimpan laporan terakhir apa adanya di metadata node.

Untuk mematikan, kosongkan variabel itu dan restart Agent, lalu `systemctl disable --now sakala-egress-watch`. File ringkasannya ikut terhapus.

### Hak akses

Service ini tidak berjalan sebagai root. Unit memakai user sementara (`DynamicUser`) dengan satu capability, `CAP_NET_ADMIN`, yang diminta kernel untuk berlangganan event conntrack. Capability itu cukup besar: pemegangnya bisa mengubah interface dan aturan firewall node. Karena itu unit menutup sisanya: hanya socket netlink, tanpa socket internet, tanpa akses ke socket Docker, filesystem read-only selain `/run/sakala-egress-watch`, dan daftar system call yang dibatasi. Masukan dari tenant yang dibaca proses ini hanya angka dan alamat yang sudah ditulis ulang oleh kernel dan `conntrack`.

Agent membaca `summary.json` sebagai user-nya sendiri; file itu bermode 0644.

### Setelan

| Variabel | Default | Arti |
| --- | --- | --- |
| `SAKALA_EGRESS_WATCH_CONNTRACK` | `/usr/sbin/conntrack` | Binary `conntrack`. |
| `SAKALA_EGRESS_WATCH_OUTPUT` | `/run/sakala-egress-watch/summary.json` | File ringkasan. Folder induknya harus ada dan bisa ditulis. |
| `SAKALA_EGRESS_WATCH_BUFFER_BYTES` | `8388608` | Buffer socket event, antara 256 KiB dan 32 MiB. Naikkan bila `lost_events` sering di atas 0. Batas atasnya dipilih supaya antrean diperkirakan habis terbaca dalam 10 detik yang dipakai Agent saat menentukan pemilik. |
| `SAKALA_EGRESS_WATCH_LOG_LEVEL` | `info` | Filter log. |

Setelan pertama sampai ketiga juga tersedia sebagai flag; lihat `sakala-egress-watch --help`.

## Biaya

Pemantau dan `conntrack` bersama-sama, persen dari satu CPU, diukur CI (runner GitHub, kernel 7.0, `conntrack` 1.4.8) saat satu container membuka koneksi baru selama 8 detik:

| Koneksi baru per detik | CPU | Event hilang |
| --- | --- | --- |
| 300 | di bawah 1% | 0 |
| 1.000 | 1% | 0 |
| 5.000 | 7% | 0 |
| 20.000 | 29% | 0 |

Di laptop WSL yang lebih lambat, 5.000 per detik memakai 19%. Di sana sekitar 12.400 per detik, laju tertinggi yang tercapai, menghilangkan 1.417 dari 125.071 event, dan `lost_events` melaporkan tepat angka itu.

Memori proses pemantau sekitar 4 MB saat biasa. Keadaan terburuk, yaitu 256 container yang semuanya memenuhi batas catatan dengan port yang terus berganti, memakai sekitar 200 MB dan 1 sampai 2 detik CPU per menit untuk menyusun ringkasan sebesar 222 KB. `MemoryMax=320M` di unit memberi ruang di atas itu.

## Kenapa `conntrack`, bukan crate netlink

`conntrack` dipelihara proyek netfilter dan mendapat perbaikan keamanan lewat paket Ubuntu, tanpa rilis Agent. Ia berjalan sebagai proses terpisah, jadi kesalahan saat mengurai pesan kernel tidak terjadi di proses yang menyimpan hitungan, dan matinya cukup diatasi dengan menjalankannya lagi. Crate yang ada (`netlink-packet-netfilter` 0.4.0, `conntrack` 0.1.5, `neli` 0.7.5, diperiksa 23 Desember 2026) masih versi 0.x, dan kode berlangganan, buffer, `ENOBUFS`, dan penguraian atributnya tetap harus ditulis sendiri di proses yang memegang `CAP_NET_ADMIN`. Yang dihemat hanya CPU untuk mencetak dan membaca teks, dan ukurannya di atas menunjukkan biaya itu kecil pada laju yang wajar.

## Batas

- **Filter egress menyembunyikan pemindaian yang ditolaknya.** Pemblokiran tujuan dan pembatas laju di `sakala-deployment` punya mode sendiri-sendiri. Bila pemblokiran sudah `enforce`, percobaan ke rentang privat, ke port node, dan ke TCP 25 tidak pernah terlihat di laporan ini, walaupun pembatas lajunya masih `audit`; laporan yang bersih bukan bukti tidak ada pemindaian ke jaringan privat. Setelah pembatas laju ikut menolak, percobaan ke tujuan publik yang ditolak tidak menjadi event, jadi ambang yang lebih tinggi dari pembatas itu tidak akan pernah tercapai di laporan ini. Pakai counter filter untuk melihat yang ditolak.
- Alamat, port, dan pasangan yang berbeda di atas batas catatan adalah batas bawah, ditandai `distinct_capped`.
- Angka 10 menit bergerak per menit, bukan per detik.
- Penyebaran pelan di bawah ambang lapor tidak masuk daftar, tetapi tetap dihitung di `node.new_conns`.

## Pengujian

`scripts/smoke-egress-watch.sh` menjalankan unit contoh di kernel sungguhan bersama Docker dan gVisor, memindai namespace milik mesin itu sendiri, lalu memeriksa hitungan, celah saat `conntrack` dibunuh, restart Docker, tabel penuh, dan biaya. CI menjalankannya di setiap PR. Skrip ini mengubah mesin, jadi jangan dijalankan di node.
