# Sakala Edge: sinkronisasi route

`sakala-edge` adalah service kecil yang menjaga Caddy di host Edge tetap melayani tabel route terbaru dari `sakala-api`, dan tetap melayani tabel terakhir yang baik saat API tidak bisa dihubungi. Sakala Edge terdiri dari Caddy (data plane) dan service ini, sesuai tahap 2 [ADR-019](https://sakala.dev/docs/proyek/adr/): Edge menarik tabel route dengan kredensialnya sendiri, menyimpan salinan terakhir yang baik, dan tabel yang basi tetap melayani, bukan gagal tertutup.

Edge tidak menjalankan kode tenant dan tidak membuka port TCP. Satu-satunya listener-nya adalah unix socket handler tahan, dan itu hanya ada kalau [fitur tahan](#menahan-navigasi-sampai-aplikasi-bangun) dinyalakan. Tokennya hanya bisa membaca tabel route. Traefik sempat dipertimbangkan, tetapi ditolak karena tidak menyimpan konfigurasi hasil polling ke disk: restart saat API mati berarti semua route hilang.

```txt
start
-> baca routes.json (snapshot), cek ulang, render, validate + reload bila isinya berubah
-> loop:
     GET /api/edge/v1/routes (If-None-Match: "<revision>")
     -> tolak bila tidak valid, simpan error di status.json, backoff
     -> revision sama: tidak menulis apa pun
     -> tulis routes.caddy (tmp + rename) -> caddy validate -> reload
        -> gagal: kembalikan routes.caddy lama, reload lagi
        -> berhasil: tulis routes.json
```

Binary `sakala-edge` dibangun dari workspace yang sama dengan Agent dan memakai ulang aturan domain (`ProjectDomainSuffixes`), process runner, dan backoff milik Agent. Asset rilisnya `sakala-edge-linux-x86_64`, dengan checksum di `SHA256SUMS` yang sama.

## Kontrak dengan API

Edge memanggil `GET {SAKALA_API_URL}/api/edge/v1/routes` dengan header `Authorization: Bearer <SAKALA_EDGE_TOKEN>` dan `Accept: application/json`, ditambah tiga header yang melaporkan keadaannya (lihat [Laporan ke API](#laporan-ke-api)). Sisi API dijelaskan di `docs/EDGE_API.md` milik `sakala-api`; kontrak di bawah adalah yang diharapkan Edge.

```json
{
  "generated_at": "2026-11-18T03:00:00Z",
  "revision": "sha256:9f86d081884c7d65",
  "expected_minimum_routes": 2,
  "routes": [
    {
      "host": "blog.sakala.app",
      "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a",
      "upstreams": ["10.0.47.201:8180", "10.0.47.202:8180"]
    },
    {
      "host": "shop.sakala.app",
      "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b",
      "upstreams": ["10.0.47.201:8180"]
    }
  ]
}
```

| Field | Tipe | Arti |
| --- | --- | --- |
| `generated_at` | string RFC 3339, wajib | Waktu tabel dibuat. Hanya dicatat di snapshot dan status. |
| `revision` | string, wajib | Identitas isi tabel, sebaiknya hash isi. 1 sampai 128 karakter `A-Z a-z 0-9 . _ : -`. Revision yang sama dianggap tabel yang sama. |
| `expected_minimum_routes` | integer `>= 0`, wajib | Jumlah project yang menurut API sedang dilayani. Tabel dengan route lebih sedikit ditolak. |
| `routes[].host` | string, wajib | Hostname project, tepat satu label di bawah suffix yang diizinkan. |
| `routes[].project_id` | UUID, wajib | Project pemilik route. Ditulis sebagai komentar di file route. |
| `routes[].upstreams` | array string, wajib | Router node yang melayani project, berupa `IP:port` (`10.0.47.201:8180`, `[fd00::1]:8180`), 1 sampai 64 entri. |

Field lain diabaikan, jadi API boleh menambah field tanpa memutus Edge versi lama.
Dua field opsional untuk custom domain, `expected_minimum_custom_routes` dan
`custom_routes`, dijelaskan di [Custom domain](#custom-domain); Edge sebelum fitur itu
mengabaikannya.

### Laporan ke API

Setiap request tabel membawa keadaan Edge, supaya API bisa memberi tahu admin saat sebuah Edge melayani tabel basi atau terus gagal:

| Header | Nilai |
| --- | --- |
| `User-Agent` | `sakala-edge/<versi>`, misalnya `sakala-edge/0.9.1`. |
| `Sakala-Edge-Applied-Revision` | Revision yang sedang dilayani Caddy: tabel terakhir yang berhasil ditulis, divalidasi, dan di-reload, revision baru yang route-nya sama persis dengan yang sudah dilayani (tanpa reload), atau snapshot yang diterima saat start. `none` sebelum ada tabel yang diterapkan, termasuk setelah snapshot ditolak saat start. |
| `Sakala-Edge-Status` | `ok` bila siklus sinkronisasi terakhir berhasil, termasuk `304` dan revision yang sama. Selain itu, kode error siklus terakhir, sama dengan `last_error.code` di `status.json` (lihat [Kapan tabel ditolak](#kapan-tabel-ditolak)): huruf kecil `snake_case`, paling panjang 64 karakter. Bila siklusnya berhasil tetapi bagian custom domain revision yang dilayani ditolak, nilainya `custom_routes_rejected` (lihat [Custom domain](#custom-domain)). |

Tabel yang ditolak atau di-rollback tidak menggeser `Sakala-Edge-Applied-Revision`; yang berubah hanya `Sakala-Edge-Status`. Header dikirim sebelum siklus itu berjalan, jadi hasil sebuah siklus baru terlihat di request berikutnya. Revision yang sama juga dipakai untuk `If-None-Match` di bawah.

### Conditional request

Fitur ini opsional bagi API. Setelah punya tabel, Edge mengirim `If-None-Match: "<revision>"`. API yang mendukungnya menjawab `304 Not Modified` tanpa body bila revision-nya masih sama; API yang tidak mendukung cukup menjawab `200` seperti biasa, dan Edge membandingkan revision sendiri. Jadi ETag yang dipakai API, bila ada, adalah revision dalam tanda kutip.

## Kapan tabel ditolak

Satu pelanggaran membuat seluruh tabel ditolak. Route yang sedang dilayani tidak berubah, `status.json` mencatat kodenya, dan polling berikutnya menunggu lebih lama (backoff).

| Kode di `status.json` | Penyebab |
| --- | --- |
| `api_unreachable` | Koneksi atau timeout (10 detik) gagal. |
| `api_status` | API menjawab selain `200`, atau `304` padahal Edge belum mengirim revision. |
| `body_too_large` | Body lebih dari 8 MiB. |
| `malformed` | Bukan JSON, field wajib hilang, tipe salah, `generated_at` bukan RFC 3339, `project_id` bukan UUID, atau angka negatif. |
| `invalid_revision` | Revision kosong, terlalu panjang, atau memakai karakter di luar daftar. |
| `empty_table` | `routes` kosong, berapa pun `expected_minimum_routes`. |
| `below_expected_minimum` | Jumlah route kurang dari `expected_minimum_routes`. |
| `too_many_routes` | Lebih dari 10.000 route. |
| `host_outside_suffixes` | Host bukan tepat satu label di bawah `SAKALA_EDGE_DOMAIN_SUFFIXES`. Aturannya sama dengan domain deployment Agent: huruf kecil, tanpa wildcard, tanpa port, label `xn--` harus punycode valid. |
| `duplicate_host` | Host yang sama muncul dua kali. |
| `no_upstreams` / `too_many_upstreams` | Route tanpa upstream, atau lebih dari 64. |
| `invalid_upstream` | Upstream bukan `IP:port` dalam bentuk kanonis dengan port bukan nol. Hostname ditolak supaya routing Edge tidak bergantung pada DNS. |
| `upstream_not_allowed` | IP upstream di luar `SAKALA_EDGE_UPSTREAM_CIDRS`. |
| `duplicate_upstream` | Upstream yang sama muncul dua kali dalam satu route. |
| `caddy_refused` | `caddy validate` atau reload gagal. File route lama dikembalikan. |
| `caddy_unavailable` | Command validate atau reload tidak bisa dijalankan sama sekali. |
| `storage` | File di state directory tidak bisa ditulis. |

Tabel kosong selalu ditolak karena tabel kosong dari API yang sedang bermasalah tidak bisa dibedakan dari tabel kosong yang sah. Akibatnya, setelah project terakhir dihapus, Edge tetap meneruskan host itu ke node lama, dan router node menjawab 404.

Karena semua nilai dicek sebelum dirender, tidak ada nilai dari API yang bisa membawa spasi, `{`, `}`, tanda kutip, atau baris baru ke Caddyfile.

## File yang dihasilkan

Edge hanya menulis di `SAKALA_EDGE_STATE_DIR` (default `/var/lib/sakala-edge`). Setiap file ditulis ke `<nama>.tmp`, di-`fsync`, lalu di-rename, sehingga Caddy, restart, atau probe monitoring tidak pernah membaca file setengah jadi.

| File | Isi |
| --- | --- |
| `routes.caddy` | Potongan Caddyfile yang diimport Caddyfile host. |
| `custom-domains.caddy` | Satu site per custom domain, diimport di tingkat atas Caddyfile host. Path-nya bisa diatur dengan `SAKALA_EDGE_CUSTOM_DOMAINS_FILE`. |
| `routes.json` | Tabel terakhir yang diterima Caddy, dalam format API. Dibaca saat start. |
| `status.json` | Status sinkronisasi untuk monitoring. |

Contoh `routes.caddy` untuk dua project, salah satunya dilayani dua node:

```caddyfile
# Managed by sakala-edge. Do not edit: the next sync replaces this file.
# Routes: 2

# Project 0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a
@sakala_edge_blog_sakala_app host blog.sakala.app
handle @sakala_edge_blog_sakala_app {
	reverse_proxy 10.0.47.201:8180 10.0.47.202:8180 {
		lb_policy least_conn
		lb_try_duration 5s
		lb_try_interval 250ms
		fail_duration 10s
	}
}

# Project 0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b
@sakala_edge_shop_sakala_app host shop.sakala.app
handle @sakala_edge_shop_sakala_app {
	reverse_proxy 10.0.47.201:8180
}
```

Setiap project menjadi satu matcher `host` dan satu blok `handle`, diurutkan menurut host. Dengan lebih dari satu node, Caddy memilih node dengan request aktif paling sedikit, mencoba node lain selama 5 detik bila satu node tidak menjawab, dan tidak mengirim request ke node yang gagal selama 10 detik (passive health check). Nilainya sama dengan route replika di router node; alasannya ada di [Caddy Integration](CADDY_INTEGRATION.md). Dengan satu node, opsi itu tidak ditulis, karena menandai satu-satunya node sebagai mati hanya mengubah satu request gagal menjadi 503 selama 10 detik. Caddy meneruskan header `Host` apa adanya, dan itu yang dipakai router node untuk memilih project. Karena Caddy host tidak mempercayai pengunjung sebagai proxy, ia menimpa `X-Forwarded-For`, `X-Forwarded-Proto`, dan `X-Forwarded-Host` dengan yang ia lihat sendiri (alamat pengunjung, `https`, host). Router node mempercayai header itu hanya dari alamat asal Edge yang terdaftar di `SAKALA_RUNTIME_TRUSTED_PROXIES` di node tersebut; setiap host Edge baru harus ditambahkan di sana. Lihat [Alamat klien dan header forwarded](CADDY_INTEGRATION.md#alamat-klien-dan-header-forwarded).

Revision dan `generated_at` sengaja tidak ditulis ke `routes.caddy`. Dengan begitu, revision baru yang isinya sama tidak memicu reload Caddy; Edge hanya memperbarui `routes.json` dan `status.json`.

## Caddyfile host

TLS, listener, dan jawaban untuk host yang tidak dikenal tetap di konfigurasi statis. File yang dihasilkan diimport di dalam site wildcard. Contoh lengkap ada di [`examples/edge/Caddyfile.example`](../examples/edge/Caddyfile.example):

```caddyfile
*.sakala.app {
	tls {
		dns cloudflare {env.CF_TOKEN}
	}
	import /var/lib/sakala-edge/routes.caddy
	handle {
		header X-Robots-Tag noindex
		respond "Not found" 404
	}
	handle_errors {
		header X-Robots-Tag noindex
	}
}
```

Blok `handle` tanpa matcher selalu diurutkan Caddy paling akhir, jadi host yang tidak ada di tabel mendapat 404. `X-Robots-Tag: noindex` di sana dan di `handle_errors` menjaga 404 itu, dan 502 dari node yang tidak menjawab, tidak masuk mesin pencari. File yang sama boleh diimport di beberapa site wildcard, misalnya `*.sakala.app` dan `*.staging.sakala.app`; matcher host yang tidak cocok dengan site itu tidak pernah terpicu.

Buat `routes.caddy` kosong saat instalasi (`install -m 0644 /dev/null /var/lib/sakala-edge/routes.caddy`), karena Caddy menolak `import` ke file yang belum ada dan Caddy bisa start sebelum Edge. Bila Caddy berjalan di container, mount direktorinya, bukan filenya, supaya rename terlihat di dalam container.

## Validate dan reload

Edge menjalankan dua command tanpa shell, dipisah per spasi. Tanda kutip dan backslash ditolak saat start.

- `SAKALA_EDGE_CADDY_VALIDATE_CMD`, default `caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile`;
- `SAKALA_EDGE_CADDY_RELOAD_CMD`, default `systemctl reload caddy`.

Command berjalan dengan environment terbatas yang sama dengan child process Agent: `PATH`, `HOME`, locale, dan beberapa variabel proxy serta TLS. Variabel `SAKALA_*`, termasuk token Edge, tidak pernah diteruskan.

Default itu cocok untuk Caddy distribusi tanpa modul DNS. Host seperti di `sakala-deployment`, yang menjalankan `/usr/local/bin/caddy-cloudflare` dan membaca `CF_TOKEN` dari EnvironmentFile milik `caddy.service`, perlu dua penyesuaian. Keduanya sudah dicoba dengan Caddy 2.11.3 plus `caddy-dns/cloudflare`:

1. `caddy validate` dari Caddy distribusi gagal dengan `module not registered: dns.providers.cloudflare`. Arahkan validate ke binary yang sama dengan service.
2. Validate dengan `CF_TOKEN` kosong gagal dengan `API token '' appears invalid`, sedangkan token tiruan 40 karakter lolos, karena validate hanya memeriksa format token dan tidak menghubungi Cloudflare. Supaya Edge tidak perlu membaca token asli, beri token tiruan lewat `env`:

```dotenv
SAKALA_EDGE_CADDY_VALIDATE_CMD=env CF_TOKEN=0000000000000000000000000000000000000000 /usr/local/bin/caddy-cloudflare validate --config /etc/caddy/Caddyfile --adapter caddyfile
```

Bentuk persis dengan `env` di atas belum dijalankan di host sungguhan, jadi cek sekali saat instalasi.

Reload lewat `systemctl reload caddy` menjalankan `ExecReload` di environment `caddy.service` sendiri, sehingga token asli tetap hanya dimiliki Caddy. Jangan ganti reload dengan `caddy reload` yang dijalankan user `sakala-edge` kecuali konfigurasi tidak memakai variabel environment. `caddy reload` sendiri juga menolak konfigurasi yang tidak valid, jadi validate terpisah berguna untuk pesan error yang lebih awal dan jelas, bukan satu-satunya pengaman.

Bila validate atau reload gagal, Edge mengembalikan `routes.caddy` sebelumnya (atau menghapusnya bila sebelumnya belum ada), menjalankan reload sekali lagi, lalu mencatat error. Semantiknya sama dengan route manager Agent. Urutannya: file ditulis dan di-rename dulu, baru divalidasi, karena `caddy validate` memeriksa Caddyfile host yang mengimport `routes.caddy`, bukan file sementara. Selama jeda itu Caddy yang berjalan belum di-reload, jadi trafik tetap memakai konfigurasi lama.

## Konfigurasi

Semua variabel juga bisa diberikan sebagai flag CLI (`--api-url`, `--edge-token`, dan seterusnya). Nilai kosong dianggap tidak diisi. Nilai yang tidak valid menghentikan service saat start dengan pesan yang menyebut nama variabelnya.

| Variabel | Default | Arti |
| --- | --- | --- |
| `SAKALA_API_URL` | wajib | URL dasar `sakala-api`, `http` atau `https`, tanpa kredensial, query, atau fragment. |
| `SAKALA_EDGE_TOKEN` | wajib | Token Edge dari API. `change-me` ditolak. |
| `SAKALA_EDGE_DOMAIN_SUFFIXES` | `run.sakala.localhost,staging.sakala.app,sakala.app` | Suffix host yang diizinkan, aturan sama dengan `SAKALA_PROJECT_DOMAIN_SUFFIXES` Agent. |
| `SAKALA_EDGE_UPSTREAM_CIDRS` | `10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7` | Jaringan tempat IP upstream harus berada. Network address dengan host bit terisi (`10.0.0.1/8`) dan `/0` ditolak. Persempit ke subnet privat node, misalnya subnet WireGuard. |
| `SAKALA_EDGE_POLL_INTERVAL_SECONDS` | `5` | Jeda polling saat semuanya berhasil. |
| `SAKALA_EDGE_MAX_BACKOFF_SECONDS` | `60` | Jeda terpanjang setelah gagal berturut-turut. Jeda berlipat dua setiap kegagalan: 10, 20, 40, lalu 60 detik dengan default. Harus minimal sama dengan poll interval. |
| `SAKALA_EDGE_STATE_DIR` | `/var/lib/sakala-edge` | Lokasi `routes.caddy`, `routes.json`, dan `status.json`. |
| `SAKALA_EDGE_CUSTOM_DOMAINS_FILE` | `<SAKALA_EDGE_STATE_DIR>/custom-domains.caddy` | File site custom domain. Ditulis lewat `<path>.tmp` lalu rename, jadi direktorinya harus bisa ditulis user `sakala-edge`. |
| `SAKALA_EDGE_CUSTOM_DOMAIN_FORBIDDEN_ZONES` | `sakala.app,sakala.dev,localhost` | Zona yang tidak boleh menjadi custom domain, dipisah koma; nama di bawahnya juga ditolak. Suffix di `SAKALA_EDGE_DOMAIN_SUFFIXES` selalu ditolak. Aturan sama dengan `SAKALA_CUSTOM_DOMAIN_FORBIDDEN_ZONES` Agent. |
| `SAKALA_EDGE_CADDY_VALIDATE_CMD` | `caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile` | Lihat [Validate dan reload](#validate-dan-reload). |
| `SAKALA_EDGE_CADDY_RELOAD_CMD` | `systemctl reload caddy` | Lihat [Validate dan reload](#validate-dan-reload). |
| `SAKALA_EDGE_LOG_LEVEL` | `info` | Filter `tracing`, log berformat JSON. |
| `SAKALA_EDGE_HOLD_ENABLED` | `false` | `true` menyalakan [fitur tahan](#menahan-navigasi-sampai-aplikasi-bangun). Selain `true` dan `false` ditolak. Selama `false`, variabel `HOLD_*` lain tidak dibaca sama sekali, dan `routes.caddy` serta `custom-domains.caddy` sama byte per byte dengan versi tanpa fitur ini. |
| `SAKALA_EDGE_HOLD_WAKE_URL` | kosong | Endpoint wake publik dengan `{label}` tepat sekali di path, misalnya `https://api.sakala.dev/api/v1/public/projects/{label}/wake`. `http` atau `https`, tanpa kredensial, query, atau fragment. Kalau kosong, navigasi tetap ditahan tetapi tidak ada yang membangunkan project (untuk upstream yang bukan node Sakala), dan Edge mencatat peringatan saat start. |
| `SAKALA_EDGE_HOLD_TIMEOUT_SECONDS` | `30` | Lama tahanan paling lama, 1 sampai 60 detik. |
| `SAKALA_EDGE_HOLD_MAX_PER_PROJECT` | `50` | Tahanan bersamaan per project, 1 sampai 2000. |
| `SAKALA_EDGE_HOLD_MAX_TOTAL` | `500` | Tahanan bersamaan untuk semua project, minimal sebesar nilai per project dan paling banyak 2000. Batas atas itu, ditambah 64 koneksi cadangan dan socket lain milik Edge, tetap jauh di bawah `LimitNOFILE=4096` di unit. |
| `SAKALA_EDGE_HOLD_SOCKET` | `/run/sakala-edge/hold.sock` | Unix socket handler tahan. Path absolut, hanya `[A-Za-z0-9/._-]`, karena ditulis ke `routes.caddy`. |
| `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED` | `false` | `true` juga menahan request Googlebot dan bingbot yang lolos verifikasi DNS (lihat [Crawler mesin pencari](#crawler-mesin-pencari)). Hanya dibaca kalau `SAKALA_EDGE_HOLD_ENABLED=true`. Selain `true` dan `false` ditolak. Selama `false`, kedua file sama byte per byte dengan fitur tahan sebelum crawler bisa ditahan. Saat `true`, Edge membaca `/etc/resolv.conf` ketika start dan berhenti kalau gagal. |

Edge tidak membaca file `.env` sendiri; systemd memberikannya lewat `EnvironmentFile`. Contoh ada di [`examples/edge/sakala-edge.env.example`](../examples/edge/sakala-edge.env.example).

## Snapshot dan restart

Saat start, sebelum polling pertama, Edge membaca `routes.json`, memeriksanya dengan aturan yang sama seperti respons API, lalu merender ulang. Bila hasilnya sama dengan `routes.caddy` di disk, Caddy tidak disentuh. Bila berbeda, misalnya file route hilang atau format render berubah setelah upgrade, Edge memvalidasi dan me-reload seperti biasa. Jadi restart Edge saat API mati tetap melayani semua route.

Snapshot yang tidak lolos aturan, misalnya setelah suffix atau CIDR dipersempit, ditolak dengan peringatan, dan `routes.caddy` dibiarkan seperti adanya sampai API memberi tabel yang valid.

## Monitoring

Edge tidak membuka port TCP. Kondisinya dibaca dari `status.json`, yang ditulis setelah setiap percobaan:

```json
{
  "revision": "sha256:9f86d081884c7d65",
  "route_count": 2,
  "custom_route_count": 1,
  "custom_routes_error": null,
  "generated_at": "2026-11-18T03:00:00Z",
  "source": "api",
  "last_attempt_at": "2026-11-18T03:00:05.12Z",
  "last_success_at": "2026-11-18T03:00:05.12Z",
  "consecutive_failures": 0,
  "last_error": null
}
```

`source` bernilai `snapshot` setelah start dari `routes.json` sampai API berhasil dihubungi, lalu `api`. Edge yang sehat punya `last_success_at` yang baru (beberapa kali poll interval). Tabel basi terlihat sebagai `last_success_at` yang makin lama bersama `last_error` berisi kode dari tabel di atas. Waktu ditulis dalam UTC.

API juga memantau setiap Edge dari [laporan di setiap request](#laporan-ke-api): admin mendapat peringatan bila sebuah Edge basi (revision yang dilayaninya tertinggal) atau terus gagal. Aturan dan ambangnya ada di `docs/EDGE_API.md` milik `sakala-api`. Edge yang sama sekali tidak bisa menghubungi API tidak mengirim laporan apa pun, jadi detail penyebabnya tetap hanya ada di `status.json` di host.

## Custom domain

Custom domain project (ADR-024) datang di array terpisah, karena Edge versi lama
menolak seluruh tabel bila satu host di `routes` berada di luar suffix. API hanya
memasukkan domain yang sudah `verified` dari project yang tidak dihapus. Contoh tabel
lengkap ada di [`examples/edge/route-table-custom-domains.json`](../examples/edge/route-table-custom-domains.json):

```json
{
  "expected_minimum_custom_routes": 2,
  "custom_routes": [
    {
      "host": "www.contoh.com",
      "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a",
      "upstreams": ["10.0.47.201:8180"]
    },
    {
      "host": "contoh.net",
      "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b",
      "upstreams": []
    }
  ]
}
```

| Field | Tipe | Arti |
| --- | --- | --- |
| `expected_minimum_custom_routes` | integer `>= 0`, opsional | Jumlah custom domain yang menurut API sedang dilayani. Tidak ada atau `null` berarti 0. |
| `custom_routes` | array, opsional | Tidak ada, `null`, atau `[]` berarti tidak ada custom domain. Berbeda dengan `routes`, array kosong diterima, asal `expected_minimum_custom_routes` 0. |
| `custom_routes[].host` | string, wajib | Custom domain dalam bentuk akhirnya: huruf kecil, minimal dua label, paling panjang 253 karakter, label `xn--` harus punycode valid, bukan alamat IP, bukan di bawah `SAKALA_EDGE_DOMAIN_SUFFIXES` atau `SAKALA_EDGE_CUSTOM_DOMAIN_FORBIDDEN_ZONES`. Aturannya sama dengan Agent. |
| `custom_routes[].project_id` | UUID, wajib | Ditulis sebagai komentar. |
| `custom_routes[].upstreams` | array string, wajib | Sama dengan `routes[].upstreams`, tetapi boleh kosong: project tanpa workload. Site-nya hanya mengimport snippet `sakala_not_found`, halaman 404 bermerek "Belum ada aplikasi di alamat ini" yang sama dengan site wildcard, jadi sertifikat tetap terbit dan diperpanjang dan pengunjung tidak melihat error TLS. |

Bagian custom diperiksa terpisah dari `routes`. Satu pelanggaran menolak seluruh bagian
custom, tetapi route project dari tabel yang sama tetap diterapkan, dan custom domain
yang sedang dilayani tetap dilayani dari salinan terakhir yang baik. Bentuk yang salah
di bagian custom (misalnya `custom_routes` bukan array) juga hanya menolak bagian
custom, bukan seluruh tabel. Kode status-nya satu, `custom_routes_rejected`, dengan
alasan di `custom_routes_error.reason` di `status.json`:

| `reason` | Penyebab |
| --- | --- |
| `malformed` | Bagian custom tidak sesuai bentuk: bukan array, field wajib hilang, `project_id` bukan UUID, angka minimum negatif. |
| `below_expected_minimum` | Jumlah custom domain kurang dari `expected_minimum_custom_routes`. |
| `too_many_routes` | Lebih dari 10.000 custom domain. |
| `invalid_host` | Host melanggar aturan nama di atas. |
| `duplicate_host` | Host yang sama muncul dua kali. |
| `too_many_upstreams`, `invalid_upstream`, `upstream_not_allowed`, `duplicate_upstream` | Sama dengan aturan upstream `routes`. |
| `caddy_refused` | Caddy menolak site custom yang dirender. Edge mengembalikan file custom sebelumnya dan, bila `routes.caddy` juga berubah, memvalidasi dan me-reload sekali lagi dengan route project baru dan site custom lama, jadi site custom yang ditolak Caddy tidak pernah menahan route project. |

Penolakan itu menempel pada revision yang dilayani: `304` atau revision yang sama
tetap melaporkan `Sakala-Edge-Status: custom_routes_rejected` sampai API menerbitkan
revision baru. `last_error` tetap untuk kegagalan siklus. Snapshot `routes.json`
menyimpan bagian custom yang benar-benar dilayani, bukan yang ditolak. Penolakan tidak
ikut tersimpan di disk: setelah Edge restart, ia baru dilaporkan lagi saat API
menerbitkan revision baru.

### File yang dihasilkan

```caddyfile
# Managed by sakala-edge. Do not edit: the next sync replaces this file.
# Custom domains: 2

# Project 0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b
contoh.net {
	import sakala_custom_domain_tls
	import sakala_not_found
}

# Project 0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a
www.contoh.com {
	import sakala_custom_domain_tls
	reverse_proxy 10.0.47.201:8180
}
```

Setiap custom domain menjadi satu site tingkat atas, diurutkan menurut host, sehingga
Caddy mengelola sertifikatnya sendiri: diterbitkan begitu site muncul dan berhenti
diperpanjang begitu site hilang. Tidak ada on-demand TLS dan tidak ada endpoint `ask`.
Opsi load balancing untuk lebih dari satu node sama dengan route project. Site tanpa
upstream tidak punya `reverse_proxy` dan tidak punya `handle` lain, hanya
`import sakala_not_found`; status 404 dan semua header-nya berasal dari snippet itu,
Edge tidak menambah apa pun. Site tidak
mempercayai proxy apa pun, jadi Caddy menimpa `X-Forwarded-For`, `-Proto`, dan
`-Host`, dan `Host` asli diteruskan ke router node, yang mengenal custom domain itu
dari route project (lihat [Caddy Integration](CADDY_INTEGRATION.md#custom-domain)).
File ini selalu ditulis, juga saat tidak ada custom domain, jadi import-nya tidak
pernah menunjuk file yang hilang.

### Caddyfile host

Edge tidak menulis apa pun tentang penerbit sertifikat maupun isi halaman 404.
Caddyfile host wajib mendefinisikan dua snippet sebelum mengimport file ini, di
tingkat atas, bukan di dalam site wildcard. Di `sakala-deployment` keduanya ada di
`caddy/sakala.custom-domains.<env>.Caddyfile`:

- `sakala_custom_domain_tls`: Let's Encrypt saja, lewat HTTP-01 atau TLS-ALPN-01,
  dengan akun ACME tanpa alamat email (alasannya ada di bawah contoh). Karena setiap site
  custom domain mengimportnya, blok `handle_errors` di sini juga memberi `noindex` pada
  error Caddy host sendiri, misalnya 502 saat node tidak menjawab.
- `sakala_not_found`: satu blok `handle` yang memasang header halaman (HTML, `no-store`,
  `noindex`, CSP) dan menjawab halaman "Belum ada aplikasi di alamat ini" dengan 404,
  halaman yang sama dengan site wildcard untuk project yang tidak dikenal.
 Contoh ada di
[`examples/edge/custom-domains.Caddyfile.example`](../examples/edge/custom-domains.Caddyfile.example):

```caddyfile
(sakala_custom_domain_tls) {
	tls {
		issuer acme {
			dir https://acme-v02.api.letsencrypt.org/directory
		}
	}
	handle_errors {
		header X-Robots-Tag noindex
	}
}

(sakala_not_found) {
	handle {
		header {
			Content-Type "text/html; charset=utf-8"
			Cache-Control "no-store"
			X-Robots-Tag "noindex"
		}
		respond <<NOT_FOUND
			<!doctype html>
			...
			NOT_FOUND 404
	}
}

import /var/lib/sakala-edge/custom-domains.caddy
```

Opsi global `acme_dns` tidak boleh ada di Caddy host: Caddy menyalin penyedia DNS
global ke setiap issuer ACME, sehingga sertifikat custom domain akan dicoba lewat
DNS-01 di zona yang bukan milik Sakala dan selalu gagal.

Snippet sengaja tidak memakai `email`. Let's Encrypt berhenti mengirim email
pengingat kedaluwarsa sejak 4 Juni 2025
([pengumuman](https://letsencrypt.org/2025/01/22/ending-expiration-emails/),
[expiration emails](https://letsencrypt.org/docs/expiration-emails/)), dan alamat
yang dikirim lewat ACME tidak lagi disimpan di akun, melainkan diteruskan ke sistem
mailing list ISRG
([layanan berakhir](https://letsencrypt.org/2025/06/26/expiration-notification-service-has-ended)).
Field `contact` juga opsional menurut
[RFC 8555 bagian 7.1.2](https://www.rfc-editor.org/rfc/rfc8555#section-7.1.2).
Karena itu command validate Edge cukup memberi `CF_TOKEN` tiruan, misalnya
`env CF_TOKEN=0000000000000000000000000000000000000000 /usr/local/bin/caddy-cloudflare validate ...`.

Rollback `sakala-edge` ke versi tanpa custom domain tidak mengosongkan file ini, jadi
site lama tetap dilayani dan tidak pernah berubah. Tulis file kosong lalu reload Caddy
sebelum rollback.

## Menahan navigasi sampai aplikasi bangun

Tanpa fitur ini, pengunjung project yang tidur mendapat halaman "sedang dinyalakan" dari router node. Halaman itu memanggil endpoint wake lewat JavaScript, lalu me-reload dirinya setiap 3 detik. Dengan `SAKALA_EDGE_HOLD_ENABLED=true`, Edge menahan navigasi halaman itu sendiri sampai aplikasinya bangun, jadi pengunjung langsung mendapat aplikasinya setelah menunggu beberapa detik, tanpa melihat halaman tunggu.

Halaman tidur dari runtime membawa header `Sakala-Sleeping`: `waking` di halaman yang membangunkan project, `unavailable` di halaman project yang tidak boleh dibangunkan (misalnya suspended). Hanya `waking` yang ditahan. Di halaman tidur, nilainya selalu salah satu dari dua itu. Aplikasi yang menjawab 503 sendiri, misalnya Laravel dengan `artisan down --retry`, tidak membawa header ini dan tidak ditahan.

Aplikasi tidak bisa memalsukan penanda ini. Route serving di router node membuang `Sakala-Sleeping` dari setiap respons aplikasi (`header_down -Sakala-Sleeping`), jadi hanya halaman tidur milik Agent yang membawanya. Tanpa itu, aplikasi yang mengirim `503` dengan `Sakala-Sleeping: waking` akan membuat pengunjungnya ditahan sampai timeout, dan tahanan palsu itu ikut memakai slot `SAKALA_EDGE_HOLD_MAX_TOTAL` yang dipakai bersama semua project. Route yang ditulis Agent versi sebelumnya belum punya baris ini sampai project-nya dideploy, di-restart, dibangunkan, atau route-nya di-refresh; selama itu risikonya tetap ada untuk project tersebut. Dibuktikan di smoke test: aplikasi yang mengirim penanda itu sampai ke Edge tanpa penanda dan tidak ditahan.

Alurnya:

```txt
GET + Sec-Fetch-Mode: navigate
-> Caddy proxy ke node seperti biasa
   -> bukan 503 dengan Sakala-Sleeping: waking: jawaban node diteruskan
   -> 503 waking: request asli dikirim ke handler tahan lewat unix socket
      -> handler: wake lewat endpoint publik, cek node setiap 500 ms
      -> handler menjawab 204 saat node tidak lagi menjawab waking, waktu habis, atau Edge berhenti
   -> Caddy proxy request asli ke node sekali lagi
      -> aplikasi sudah naik: pengunjung mendapat aplikasinya
      -> belum: pengunjung mendapat halaman tunggu seperti tanpa fitur ini
```

Yang ditahan hanya `GET` dengan `Sec-Fetch-Mode: navigate`, yaitu browser yang membuka halaman. `fetch` dari SPA, `HEAD`, metode lain, upgrade WebSocket, dan bot yang tidak mengirim header itu langsung mendapat halaman tunggu. Googlebot dan bingbot yang terverifikasi bisa ikut ditahan dengan flag tersendiri; lihat [Crawler mesin pencari](#crawler-mesin-pencari).

### Handler tahan

- **Admission**, berurutan: project yang sedang cooldown langsung dilepas tanpa wake; kalau semua slot (`SAKALA_EDGE_HOLD_MAX_TOTAL`) penuh, request dilepas, tetapi project tetap dibangunkan paling banyak sekali per 15 detik; kalau slot project penuh (`SAKALA_EDGE_HOLD_MAX_PER_PROJECT`), request dilepas. Host yang tidak ada di tabel yang sedang dilayani, dan host tanpa label project saat wake URL diisi, langsung dilepas.
- **Wake.** Tahanan pertama sebuah project memulai satu loop untuk project itu: `POST` tanpa body dan tanpa kredensial ke `SAKALA_EDGE_HOLD_WAKE_URL` dengan `{label}` diganti, segera lalu setiap 15 detik selama masih ada tahanan, dengan `User-Agent: sakala-edge/<versi>`, timeout 5 detik, dan tanpa mengikuti redirect. Itu paling banyak 4 wake per menit per project, di bawah batas API 6 per menit. Batas itu juga berlaku lintas tahanan: Edge mengingat kapan project terakhir dibangunkan, jadi loop baru, misalnya dari navigasi yang berulang kali dibuka lalu dibatalkan, baru mengirim wake setelah wake sebelumnya berumur 15 detik. Label host project adalah label pertama host-nya (`blog` untuk `blog.sakala.app`); custom domain memakai label route project yang `project_id`-nya sama. 2xx, 408, 429, 5xx, redirect, dan error jaringan: tetap menunggu, cek node yang menentukan. 409 (misalnya workspace penuh): semua tahanan project itu dilepas dan cooldown dimulai. 4xx lain, misalnya 404 (wake URL salah) atau 403 (pemeriksaan bot di depan API menolak Edge): mengulang tidak akan membantu, jadi tahanan dilepas, cooldown dimulai, dan Edge mencatat peringatan sekali; halaman tunggu tetap bisa membangunkan project dari browser pengunjung.
- **Cek node.** Setiap 500 ms, Edge mengirim `HEAD /` dengan `Host` host yang ditahan ke setiap upstream route itu (timeout 2 detik, tanpa redirect). Project dianggap siap kalau tidak ada upstream yang menjawab dengan `Sakala-Sleeping: waking`. Error transport dihitung sebagai "tanpa penanda": tahanan dilepas dan proxy Caddy yang memutuskan jawabannya.
- **Selesai.** Setiap tahanan menunggu sampai project siap, waktunya habis (`SAKALA_EDGE_HOLD_TIMEOUT_SECONDS`), wake ditolak, atau Edge berhenti, lalu mendapat 204. Handler tidak pernah menjawab selain 204. Tahanan yang waktunya habis membuat project masuk cooldown 120 detik, supaya reload halaman tunggu tidak ditahan berulang-ulang.

Setiap tahanan yang dilepas menulis satu baris log `hold released` dengan `project_id`, `host`, `kind` (`navigation` atau `crawler`), `outcome`, dan `waited_ms`. Nilai `outcome`: `ready`, `timeout`, `over_project_cap`, `over_total_cap`, `cooldown`, `cannot_wake`, `no_wake_target`, `unknown_host`, `shutdown`, dan `cancelled` saat Caddy menutup koneksi sebelum tahanan selesai, misalnya karena pengunjung pergi. Request crawler menambah `over_crawler_cap` dan `crawler_unverified`, serta field `crawler`, `verified`, `verification`, dan `peer` (lihat [Crawler mesin pencari](#crawler-mesin-pencari)). Setiap wake menulis `hold wake requested` dengan status dan `latency_ms`, atau `hold wake request failed`.

Handler membaca daftar host dari tabel yang terakhir diterima Caddy, bukan dari respons API yang belum diterapkan. Saat start, socket lama (hanya kalau memang socket) dihapus, socket baru di-bind sebelum sync pertama, lalu diberi mode `0666` supaya Caddy yang berjalan sebagai user lain bisa terhubung. Direktorinya (`RuntimeDirectory=sakala-edge`, `0755`) yang menjaga file itu tidak bisa diganti orang lain. Saat SIGTERM, handler berhenti mendengarkan dan menghapus socket, lalu semua tahanan dilepas dengan 204 dan koneksi yang menganggur ditutup.

### Blok di `routes.caddy`

Setiap route mendapat blok tahan sebelum blok biasanya. Contoh untuk satu node, dengan timeout 30 detik:

```caddyfile
# Project 0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a
@sakala_hold_blog_sakala_app {
	host blog.sakala.app
	method GET
	header Sec-Fetch-Mode navigate
}
handle @sakala_hold_blog_sakala_app {
	reverse_proxy 10.0.47.201:8180 {
		@sakala_edge_waking {
			status 503
			header Sakala-Sleeping waking
		}
		handle_response @sakala_edge_waking {
			reverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {
				lb_policy first
				lb_try_duration 35s
				lb_try_interval 100ms
				fail_duration 5s
				transport http {
					response_header_timeout 32s
					keepalive 10s
				}
				@sakala_edge_released status 204
				handle_response @sakala_edge_released {
				}
			}
			reverse_proxy 10.0.47.201:8180
		}
	}
}
@sakala_edge_blog_sakala_app host blog.sakala.app
handle @sakala_edge_blog_sakala_app {
	reverse_proxy 10.0.47.201:8180
}
```

Route dengan beberapa node memakai opsi balancing yang sama dengan blok biasanya di kedua `reverse_proxy` ke node. Matcher blok tahan memakai awalan `@sakala_hold_`, bukan `@sakala_edge_`, supaya namanya tidak pernah sama dengan matcher route host lain. Site custom domain yang punya node mendapat blok yang sama dengan matcher `@sakala_hold` tanpa baris `host`, sebelum `reverse_proxy`-nya.

Perilaku Caddy yang menjadi dasar blok ini dibuktikan dengan Caddy 2.11.3 sungguhan (`real_caddy_holds_a_navigation_until_the_node_wakes`):

- `handle_response` yang kosong meneruskan request ke handler berikutnya, yaitu `reverse_proxy` kedua ke node.
- Node adalah upstream kedua proxy handler (`lb_policy first`). Socket yang tidak ada atau yang ditinggal handler mati membuat request jatuh ke node dalam sekitar 0,1 detik, dan pengunjung mendapat halaman tunggu, bukan 502.
- Handler yang mati di tengah tahanan juga jatuh ke node, karena `lb_try_duration` sama dengan timeout ditambah 5 detik. Dengan jendela 1 detik, handler yang mati 3 detik setelah tahanan mulai menghasilkan 502. `response_header_timeout` (timeout ditambah 2 detik) memastikan handler yang macet tidak menahan pengunjung lebih lama dari itu.
- `caddy reload` saat ada tahanan selesai dalam sekitar 0,3 detik, dan request yang sedang ditahan selesai di konfigurasi lama.

Setelah socket gagal sekali, Caddy tidak memakainya selama 5 detik (`fail_duration`), jadi selama Edge restart, navigasi mendapat halaman tunggu seperti tanpa fitur ini.

Handler menerima paling banyak `SAKALA_EDGE_HOLD_MAX_TOTAL` ditambah 64 koneksi sekaligus; koneksi di atas itu langsung ditutup dan Caddy mengirim request-nya ke node. Handler menutup koneksi yang 30 detik tidak mengirim kepala request. Di hyper 1.9 batas ini juga berlaku untuk koneksi keep-alive yang menganggur menunggu request berikutnya, jadi blok tahan memberi transport Caddy `keepalive 10s`: Caddy selalu menutup koneksi yang menganggur lebih dulu, dan tidak pernah mengirim request ke koneksi yang sedang ditutup handler (Caddy akan menghitungnya sebagai handler gagal dan menghindari socket selama `fail_duration`). Saat SIGTERM, handler berhenti mendengarkan dan menghapus socket sebelum menunggu tahanan selesai, jadi navigasi baru langsung jatuh ke node, tidak menunggu di antrean koneksi.

### Crawler mesin pencari

Dengan `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED=true` (hanya bersama `SAKALA_EDGE_HOLD_ENABLED=true`), Edge juga menahan dan membangunkan project untuk Googlebot dan bingbot, tetapi hanya setelah alamat pengirimnya terbukti milik crawler itu. Alasannya dari dokumentasi Google Search Central: 503 yang berulang membuat crawl melambat dan lama-lama URL dibuang dari index, dan 503 pada `robots.txt` membuat Google berhenti meng-crawl situs itu selama 12 jam. Karena itu yang ditahan adalah setiap `GET` dengan `User-Agent` yang menyebut crawler, untuk path apa pun, termasuk `robots.txt`, bukan hanya navigasi. Desainnya ada di `audit/DESIGN_SEO_SLEEP_2026-12-11.md` bagian c.

**Blok di file route.** Setiap route, dan setiap site custom domain yang punya node, mendapat blok kedua setelah blok navigasi:

```caddyfile
@sakala_crawler_blog_sakala_app {
	host blog.sakala.app
	method GET
	header_regexp User-Agent (?i)\b(googlebot|bingbot)\b
}
handle @sakala_crawler_blog_sakala_app {
	# sama dengan blok navigasi, kecuali di proxy ke handler:
	reverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {
		lb_policy first
		lb_try_duration 35s
		lb_try_interval 100ms
		fail_duration 5s
		header_up Sakala-Edge-Hold crawler
		header_up Sakala-Edge-Peer {http.request.remote.host}
		transport http {
		...
```

`{http.request.remote.host}` adalah peer TCP koneksi yang dilihat Caddy, bukan `X-Forwarded-For` atau `client_ip`, dan `header_up` menimpa nilai apa pun yang dikirim klien, jadi klien tidak bisa menyebut alamat crawler sungguhan sebagai peer-nya. Proxy ke handler di blok navigasi mendapat `header_up Sakala-Edge-Hold navigation`, jadi navigasi juga tidak bisa mengaku crawler. Blok navigasi ada di depan, sehingga browser yang `User-Agent`-nya menyebut crawler tetap ditahan sebagai navigasi seperti sebelumnya. Matcher-nya memakai awalan `@sakala_crawler_` (dan `@sakala_crawler` di site custom domain), yang berbeda dari awalan matcher lain sebelum nama host dimulai.

**Verifikasi**, mengikuti cara yang didokumentasikan Google dan Bing:

1. Keluarga crawler diambil dari `User-Agent`: kata `googlebot` atau `bingbot` utuh, huruf besar dan kecil sama saja, seperti regex di blok. Kalau tidak ada atau keduanya ada, request tidak diverifikasi.
2. Reverse lookup (PTR) alamat peer. Paling banyak 3 nama pertama yang dilihat. Sebuah nama hanya dihitung kalau berada di bawah domain crawler itu, dicocokkan di batas label: `googlebot.com` untuk Googlebot dan `search.msn.com` untuk bingbot. `evilgooglebot.com`, `googlebot.com.contoh.id`, nama dengan karakter selain huruf, angka, `-`, `_`, dan titik (misalnya titik di dalam satu label, yang ditulis resolver sebagai `\.`), dan domain itu sendiri tidak dihitung. `google.com` dan `googleusercontent.com` sengaja tidak diterima, karena keduanya juga memuat host yang bukan Googlebot. Alamat Bing tidak lolos sebagai Googlebot, dan sebaliknya.
3. Forward lookup nama itu, dalam huruf kecil dan sebagai FQDN sehingga search domain host tidak pernah ditambahkan: A untuk peer IPv4 dan AAAA untuk IPv6. Hasilnya harus memuat alamat peer. Pemilik reverse zone sebuah alamat bisa menulis nama apa pun di PTR-nya, tetapi tidak bisa menulis forward zone `googlebot.com`.
4. Peer IPv4 yang datang sebagai `::ffff:a.b.c.d` diperlakukan sebagai alamat IPv4-nya.

Lookup memakai resolver host dari `/etc/resolv.conf` lewat `hickory-resolver`, tanpa file hosts, dan setiap lookup dibatasi 2 detik. Lookup yang gagal atau habis waktu dihitung tidak lolos. Request yang tidak lolos langsung dilepas dengan outcome `crawler_unverified`, tidak membangunkan apa pun, tidak memakai slot, dan mendapat halaman tunggu dari node seperti tanpa fitur ini. Request yang lolos masuk admission yang sama dengan navigasi dan memakai loop wake project yang sama, termasuk cooldown.

**Batas.**

| Batas | Nilai | Keterangan |
| --- | --- | --- |
| Tahanan crawler per project | 5 | Juga dihitung di `SAKALA_EDGE_HOLD_MAX_PER_PROJECT` dan `SAKALA_EDGE_HOLD_MAX_TOTAL`, jadi crawler tidak pernah mengambil lebih dari yang bisa diambil navigasi. Request ke-6 dilepas dengan `over_crawler_cap`. |
| Cache hasil positif | 6 jam | Per keluarga crawler dan alamat. |
| Cache hasil negatif | 1 jam | Termasuk lookup yang gagal, jadi satu alamat palsu paling banyak memicu satu putaran lookup per jam. |
| Isi cache | 10.000 entri | Cache `moka`; saat penuh, entri yang jarang dipakai dibuang lebih dulu, sehingga crawler yang sering datang tetap tersimpan. |
| Verifikasi bersamaan | 16 | Satu verifikasi adalah satu reverse lookup beserta forward lookup-nya. Request dari alamat yang sedang diverifikasi menunggu verifikasi itu, bukan memulai yang baru. Kalau 16 sudah berjalan, request dilepas tanpa wake (`verification` `lookups_busy`), dan hasil itu tidak di-cache. |
| Lama tahanan | `SAKALA_EDGE_HOLD_TIMEOUT_SECONDS` | Dihitung sejak handler menerima request, waktu verifikasi termasuk. Verifikasi yang belum selesai saat waktu itu habis dihitung tidak lolos (`lookup_failed`), tanpa wake dan tanpa cooldown. |

Saat waktu habis, Caddy mem-proxy request ke node sekali lagi seperti navigasi, jadi crawler mendapat halaman tunggu 503 dengan `Retry-After` dan `X-Robots-Tag: noindex`, tidak pernah 200. Halaman 200 yang isinya "sedang dinyalakan" akan dianggap soft 404.

**Log.** Baris `hold released` untuk request crawler memuat `kind=crawler`, `crawler` (`googlebot` atau `bingbot`, kosong kalau `User-Agent` tidak menyebut tepat satu), `verified`, `verification`, dan `peer`. `verification` bernilai `verified`, `not_crawler_name` (tidak ada PTR di bawah domain crawler), `forward_mismatch` (ada, tetapi forward lookup-nya tidak kembali ke peer), `lookup_failed`, `lookups_busy`, `no_crawler`, atau `no_peer`. `peer` berisi alamat lengkap hanya kalau terverifikasi, karena alamat crawler bersifat publik; untuk yang lain hanya jaringannya, `/24` untuk IPv4 dan `/48` untuk IPv6.

**Di belakang proxy lain.** Request yang sampai ke Edge lewat proxy lain, misalnya custom domain yang ditaruh penyewanya di belakang Cloudflare, punya proxy itu sebagai peer, bukan crawler-nya. Verifikasinya selalu gagal, jadi crawler di domain seperti itu mendapat halaman tunggu seperti tanpa fitur ini. Ini aman karena tidak ada yang dibangunkan tanpa bukti, dan memang disengaja: Edge tidak mempercayai header forwarded dari siapa pun. Hal yang sama berlaku kalau `*.sakala.app` sendiri suatu saat di-proxy CDN di depan Edge.

**Penyalahgunaan.**

| Kasus | Hasil |
| --- | --- |
| `User-Agent` Googlebot dari alamat sembarang | Verifikasi gagal, satu putaran lookup lalu cache negatif 1 jam. Banjir alamat baru mentok di 16 verifikasi bersamaan dan dilepas tanpa wake. |
| Klien menulis `Sakala-Edge-Peer` atau `Sakala-Edge-Hold` sendiri | Ditimpa Caddy di kedua blok. |
| PTR milik penyerang menunjuk ke nama `…googlebot.com` | Forward lookup tidak kembali ke alamat penyerang. |
| Googlebot asli membangunkan banyak project | Dibatasi kuota container di API (409 melepas tahanan dan memulai cooldown) dan cooldown 120 detik. |

### Kompatibilitas dan rollback

| Kombinasi | Hasil |
| --- | --- |
| Agent tanpa header `Sakala-Sleeping` dengan Edge ini | Tidak ada penanda, jadi tidak ada yang ditahan. |
| Project yang sudah tidur sebelum Agent di-upgrade | File route lamanya tidak berpenanda; baru ditahan setelah tidur berikutnya. |
| Agent baru dengan Edge lama atau tanpa Edge | Header tambahan tidak berpengaruh. |
| `SAKALA_EDGE_HOLD_ENABLED=false` | Render identik byte per byte dengan versi tanpa fitur ini, jadi tidak ada reload Caddy. |
| `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED=false` | Render identik byte per byte dengan fitur tahan v0.21.0 dan v0.22.0, dan handler mengabaikan header `Sakala-Edge-Hold`. |
| Rollback Edge ke versi tanpa crawler | Blok crawler hilang pada render pertama; crawler kembali langsung mendapat halaman tunggu. |
| Rollback Edge ke versi sebelumnya | Render biasa. Tahanan yang sedang berjalan jatuh ke node dan mendapat halaman tunggu. |

Untuk mematikan fitur, set `SAKALA_EDGE_HOLD_ENABLED=false` lalu restart `sakala-edge`. Sync pertamanya menulis ulang kedua file tanpa blok tahan dan me-reload Caddy. Untuk mematikan hanya penahanan crawler, set `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED=false` lalu restart; navigasi tetap ditahan.

## Instalasi dengan systemd

Repository deployment yang akan memasang Edge. Bahan contohnya ada di [`examples/edge/`](../examples/edge/):

- `sakala-edge.service`: unit dengan user `sakala-edge`, `StateDirectory=sakala-edge` (mode `0755` supaya Caddy bisa membaca), `RuntimeDirectory=sakala-edge` (mode `0755`, tempat socket handler tahan), `LimitNOFILE=4096` (setiap tahanan memakai satu koneksi), dan hardening systemd. Service berhenti dengan SIGTERM; fetch yang sedang berjalan dibatalkan, tetapi penulisan dan rollback yang sedang berjalan diselesaikan dulu, dan tahanan dilepas dengan 204.
- `sakala-edge.polkit.rules`: mengizinkan user `sakala-edge` menjalankan `systemctl reload caddy`, tidak ada unit atau aksi lain.
- `sakala-edge.env.example`: environment file, dipasang `root:sakala-edge 0640` karena memuat token.
- `Caddyfile.example`: Caddyfile host.

Unit dan aturan polkit itu belum dicoba di host sungguhan.

## Pengujian

```bash
cargo test -p sakala-edge
cargo test -p sakala-edge --test edge_caddy_smoke_test -- --ignored --nocapture
```

`cargo test -p sakala-edge` juga menjalankan `edge_hold_test`, yang mengirim request HTTP/1.1 mentah ke socket handler tahan dengan wiremock sebagai endpoint wake dan node: tahanan dilepas setelah node berhenti menjawab waking, wake dikirim tanpa kredensial dan body dengan `User-Agent` Edge, cek node memakai `Host` apa adanya, 409 melepas tahanan dan memulai cooldown, 403 melepas tahanan seketika, host yang tidak dikenal langsung dilepas, shutdown menjawab semua tahanan dan menghapus socket, serta bind hanya mengganti socket lama, bukan file lain. Unit test registry berjalan dengan jam yang dijeda (cap per project dan total, timeout lalu cooldown, 409, 404, wake yang diulang dan dibagi bersama, lepas saat cek pertama tanpa penanda, shutdown, cap crawler di dalam cap project, crawler yang tidak lolos tidak memakai slot dan tidak membangunkan, timeout crawler dihitung sejak request diterima). Untuk crawler, `edge_hold_test` memakai resolver palsu lewat trait `Resolver`: crawler terverifikasi ditahan dan membangunkan project; yang tidak terverifikasi langsung dilepas tanpa wake dan dilihat dari cache negatif pada request berikutnya; navigasi yang `User-Agent`-nya menyebut crawler ditahan sebagai navigasi tanpa lookup; tanpa flag crawler, header `Sakala-Edge-Hold` diabaikan; dan crawler ke-6 dilepas seketika sementara navigasi tetap mendapat slot. Unit test verifier memakai resolver palsu yang sama untuk pencocokan di batas label, PTR milik penyerang, batas 3 nama PTR, lookup gagal dan lambat, TTL cache positif dan negatif, kapasitas cache, batas 16 verifikasi yang tidak di-cache, dan satu lookup untuk banyak request dari alamat yang sama. Test unit render membuktikan blok crawler dan `header_up`-nya, dan bahwa dengan flag mati kedua file identik dengan render sebelumnya. `real_dns_verifies_googlebot_and_nothing_else` (opt-in, `--ignored`, butuh DNS internet) memverifikasi `66.249.66.1` sebagai Googlebot lewat resolver host sungguhan dan menolak `8.8.8.8`.

Test kedua opt-in karena butuh Docker dan `caddy:2.11.3-alpine`. Test pertamanya menjalankan Caddy sungguhan dengan Caddyfile statis yang mengimport file hasil Edge (satu site HTTP dan satu site `tls internal`), memvalidasi dan me-reload lewat `docker exec`, lalu memastikan request terbagi ke dua upstream, host tanpa route mendapat 404, dan mematikan satu upstream tidak menggagalkan request berikutnya. Test keduanya mendefinisikan snippet `sakala_custom_domain_tls` dengan `tls internal`, menerapkan tabel dengan dua custom domain, lalu memastikan lewat HTTPS dengan SNI masing-masing bahwa domain dengan upstream sampai ke aplikasi dengan `Host` asli, `X-Forwarded-Proto: https`, dan `X-Forwarded-For` buatan pengunjung ditimpa, domain tanpa upstream menjawab 404 dari snippet `sakala_not_found` beserta header-nya, HTTP diarahkan ke HTTPS, dan route project tetap jalan. Test ketiganya, `real_caddy_holds_a_navigation_until_the_node_wakes`, menjalankan router node sungguhan yang melayani halaman tidur asli dari runtime, handler tahan di proses test, dan Caddy Edge dengan blok tahan, lalu membuktikan: navigasi mendapat 200 setelah node bangun; GET tanpa `Sec-Fetch-Mode`, POST, dan HEAD langsung mendapat 503; halaman unavailable tidak ditahan; reload Caddy saat tahanan berjalan tidak menunggu tahanan itu dan tahanannya tetap mendapat aplikasi; custom domain ditahan lewat HTTPS dan membangunkan project lewat label route project-nya; timeout menghasilkan halaman tunggu dan navigasi berikutnya tidak ditahan; socket yang tidak ada, socket basi, dan handler yang mati di tengah tahanan menghasilkan halaman tunggu, bukan 502; serta dengan fitur mati kedua file sama persis dengan render tanpa fitur ini dan tidak ada yang ditahan. Test keempatnya, `real_caddy_holds_only_verified_crawlers_and_sets_the_peer_itself`, menyalakan blok crawler dengan resolver palsu yang menganggap `66.249.66.1` Googlebot, lalu membuktikan: Caddy menerima blok crawler di kedua file; `GET /robots.txt` dengan `User-Agent` Googlebot dan `Sakala-Edge-Peer: 66.249.66.1` palsu dari klien langsung mendapat 503 tanpa wake, dan handler hanya pernah menanyakan peer TCP sungguhan; peer yang sama sebagai bingbot terverifikasi ditahan, membangunkan project, dan mendapat aplikasinya; crawler terverifikasi yang project-nya tidak bangun tepat waktu mendapat halaman tunggu 503 setelah timeout; dan navigasi browser yang `User-Agent`-nya menyebut Googlebot serta memalsukan kedua header masuk blok navigasi, ditahan sebagai navigasi, dan tidak memicu lookup.
