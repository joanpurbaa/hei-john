# Jhon

Asisten suara di menu bar Mac, ditulis dalam Rust. Klik ikon, klik Mulai, bicara, klik Berhenti, Jhon mengerjakannya di Brave. Option+Space sama dengan tombol Mulai/Berhenti.

## Pakai

    ./build.sh && open Jhon.app
    open Jhon.app --args --text "buka wa"          # perintah tertulis, tanpa mic (Jhon harus belum jalan)
    defaults write id.jhon.app model "token router/x-ai/grok-4.7"
    defaults write id.jhon.app base_url "https://api.x.ai/v1"
    security add-generic-password -U -a jhon -s jhon -w      # ganti API key, diketik di prompt

Klik kanan ikon untuk keluar.

## Alur

1. `src/main.rs`: ikon, popup, mic. Suara jadi teks lewat Speech framework Apple (`id-ID`, diproses di server Apple). Mic terbuka hanya antara Mulai dan Berhenti, dan menutup sendiri tanpa menjalankan apa pun setelah 2 menit diam.
2. `src/brain.rs`: teks dikirim ke model (API gaya OpenAI). Model memilih satu aksi per giliran, maksimal 30.
   Pengingat: `src/remind.rs` menyimpan ke `~/Documents/Obsidian Vault/Jhon/Pengingat.md` dan mengeceknya tiap 30 detik.
3. `src/mac.rs`: baca isi jendela depan lewat Accessibility, lalu klik atau ketik.

## Keputusan

- Konfirmasi kirim ada di kode, bukan di prompt. Klik tombol seperti Kirim/Hapus/Bayar, dan Return di luar kolom cari, memunculkan hitung mundur 3 detik. Kontak dan isi dibaca dari layar. Kalau layar berubah, batal. Kalau isi tidak terbaca, wajib klik Lanjut.
- Klik memakai aksi Accessibility dulu, mouse hanya cadangan. Klik mouse sintetis gagal saat jendela lain menutupi Brave.
- macOS 27.3 memberi izin Accessibility per aplikasi target. Jhon cukup diberi Brave. Cek izin memakai `AXTrustedCheckOptionTargetBundleIdentifier`.
- `build.sh` membuat sertifikat lokal di keychain `jhon-signing`, supaya izin tidak hilang tiap build.
- Isi layar yang dibaca Jhon dikirim ke penyedia model. Di WhatsApp itu termasuk nama kontak dan chat yang terlihat.

- Satu perintah = satu tujuan = satu tab. `open_url` memakai lagi tab milik perintah itu, atau tab aktif kalau situsnya sama. Selain itu buka satu tab baru, supaya tab user tidak tertimpa.
- Model hanya melihat dua layar terakhir. Tiap aksi wajib punya `reason`, yang tetap ada di riwayat sebagai ingatannya. Tanpa itu dia lupa dan mengulang langkah.
- Kalau Brave di depan, isi tab aktif dan judul semua tab ikut dikirim sejak langkah pertama.

- Catatan Obsidian adalah satu-satunya data pengingat. Format: `- [ ] isi (@2026-12-26 10:00)`. `[x]` = beres, 🔔 = notif sudah dikirim. Edit di Obsidian ikut terbaca.
- Pengecekan berkala dipakai, bukan jadwal notifikasi macOS, supaya yang lewat saat Mac tidur atau Jhon mati tetap muncul begitu nyala.
- Kalau izin notifikasi mati, pengingat muncul di popup Jhon dan terbuka sampai ditutup. Izinnya harus dicek sendiri, karena macOS menerima notif tanpa error walaupun ditolak.
- Tanpa jam = 10:00. Antara 00:00 dan 04:00, "besok" = tanggal hari ini.
- Jhon mendaftar sebagai Login Item saat pengingat pertama disimpan.

## Uji

    cargo test
    cd tests && python3 -m http.server 8765 --bind 127.0.0.1
    open Jhon.app --stderr /tmp/jhon.err --args --text "buka http://127.0.0.1:8765/fake-chat.html, terus chat yosephine, bilang halo"

Halaman palsu ini meniru WhatsApp. Pesan yang "terkirim" muncul di log server sebagai `/sent?to=...`.

## Log

- 25 Des 2026: versi pertama. Lolos di halaman palsu lewat perintah tertulis. Belum terbukti: suara (log Jhon tidak mencatat pemakaian mic saat diuji), WhatsApp asli, dan Grok (saldo provider di 9router habis, sementara memakai `project-manager`).
- 25 Des 2026: tombol Mulai/Berhenti. Perbaikan tab berserakan: "buka youtube, terus channel, terus video terakhir" dari 3 tab jadi 1. Suara versi pertama terbukti jalan dari log. Alur Mulai/Berhenti dengan mic asli belum diuji.
- 25 Des 2026: pengingat lewat Obsidian dan notifikasi Mac. Lolos: dua pengingat dalam satu kalimat, tidak terkirim dua kali, dan pengingat yang lewat saat Jhon mati muncul di popup. Banner macOS belum terbukti, karena izinnya masih tercatat Denied. Belum didukung: pengingat berulang. Belum diuji: restart Mac sungguhan.