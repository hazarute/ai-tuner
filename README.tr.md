# AI Tuner

[English](README.md) | Türkçe

Linux için dil modeli yönetimli, kendi kendine öğrenen işlemci ve ekran kartı undervolt ve hız ayarlayıcısı.

AI Tuner, işlemciniz ve ekran kartınız için kararlı undervolt ve hız ayarlarını elle deneme-yanılma yapmadan bulmayı amaçlar. Siz bir hedef seçeceksiniz, seçtiğiniz dil modeli de sıradaki ayarın hangisi olacağına, ne kadar değişeceğine ve ne zaman durulacağına karar verecek; sistem bu şekilde tasarlanıyor. Ayrı ve yetkili bir servisin her değişikliği küçük ve sınırlı adımlarla uygulaması, her değeri sabit güvenlik sınırlarına karşı denetlemesi ve kararlılıktan şüphe edildiğinde bilinen son güvenli ayarlara dönmesi planlanıyor.

## Proje durumu

Erken geliştirme aşamasında. Henüz son kullanıcıya hazır bir şey yok.

Bugün var olanlar:

- Yedi Rust paketi (crate): ortak tipler ve mesajlar (`aituner-schema`), donanım modülü sözleşmesi (`aituner-hw-api`), benzetim işlemci ve ekran kartı (`aituner-hw-sim`), donanım servisi (`aituner-hwd`; sınır denetimini, aday ve bilinen son güvenli ayarları, çökme ve açılış döngüsü korumasını, sıcaklık ve kalp atışı bekçilerini ve yerel bir denetim soketini içerir, hepsi benzetim üzerinde test edilmiştir), işletim sistemi sözleşmesi (`aituner-platform`) ile Linux uygulaması (`aituner-platform-linux`) ve doğrulamalı işlemci yükleri (`aituner-stress`).
- Donanım servisi için Linux platform desteği. Sistemi çoğunlukla yalnızca okur; tek istisnalar geçici bir uyku kilidi ve aşağıda anlatılan isteğe bağlı bekçi anahtarıdır:
  - Başlangıçta önceki açılışın çekirdek günlüğünü işlemci makine kontrolü ve NVIDIA ekran kartı hataları için tarar; her önceki açılışı en fazla bir kez bildirir. Bu olaylar danışma gerektiren olay olarak işaretlenir; bunu değerlendiren bir ayar döngüsü henüz yoktur.
  - Servis çalıştığı sürece uykuyu kısa süre geciktiren geçici bir uyku kilidi tutar. Bilgisayar uykuya girmeden önce test edilen ayar bilinen son güvenli ayara geri alınır. Bilgisayar uyurken hiçbir değişiklik kabul edilmez; uyanınca ayarlar yeniden yazılıp doğrulanır (yalnız izleme kipinde sadece gözlenir).
  - Varsayılan olarak kapalı bir donanım bekçisi (watchdog) anahtarı. Yalnızca `aituner-hwctl watchdog on` ya da `off` ile istenince değişir ve `/etc` altındaki hiçbir dosyayı düzenlemez, sürücüyü kaldırmaz, bekçinin geri dönüşsüz (nowayout) ayarını değiştirmez. Anahtar açıkken servis her başlangıçta bekçiyi yeniden kurar.
- Yaklaşan yapay zekâ katmanı için yapı taşları, donanım servisi bunları henüz kullanmaz: masaüstü oturumunun boşta durumundan boşta algılama ve test sırasında bilgisayarı uyanık tutan bir kilit.
- Doğrulamalı işlemci yükleri (`aituner-stress`): hafif, ağır, tüm çekirdek ve dönüşümlü yük/dinlenme desenleri; her biri seçilen işlemci çekirdeklerine sabitlenir. Her turun sonucu önceden hesaplanmış bir referansla karşılaştırılır, yanlış sonuç uyuşmazlık olarak sayılır.
- Üç program: donanım servisi `aituner-hwd`, küçük bir komut satırı istemcisi `aituner-hwctl` ve yük aracı `aituner-stress`. Servis ve istemci yerleşik benzetim donanımıyla çalışır.
- Henüz gerçek donanıma hiçbir ayar yazılmaz.

## Güvenlik uyarısı

Undervolt yapmak ve hız ya da güç sınırlarını değiştirmek sistemi kararsız hâle getirebilir: uygulamalar kapanabilir, sistem donabilir ya da yeniden başlayabilir, kaydedilmemiş işler kaybolabilir. Bu yazılım hiçbir garanti vermez (bkz. [Lisans](#lisans)). Kullanım sorumluluğu size aittir.

AMD, Curve Optimizer dahil Precision Boost Overdrive ayarlarını hız aşırtma (overclock) sayar; bu, işlemcinizin garantisini etkileyebilir. Kullanmadan önce donanım üreticinizin garanti koşullarına bakın.

Linux'ta bu ayarlar donanım yazılımına (firmware) kaydedilmez; bilgisayar yeniden başlatılınca sıfırlanır.

Güvenlik katmanları. Donanım servisinde uygulandılar ve benzetim üzerinde test edildiler; gerçek donanımda kullanılmaları planlanıyor:

- Donanım servisinin uyguladığı, dil modelinin aşamayacağı kesin sınırlar.
- Bir ayarın tek adımda ne kadar değişebileceğine üst sınır.
- Her yazılan değerin geri okunarak doğrulanması.
- Bir eşik aşıldığında test edilen ayarı geri alan sıcaklık bekçisi.
- Açılışta çökme algılama: çökme sırasında test edilmekte olan ayar başarısız sayılır ve bilinen son güvenli ayarlar geri yüklenir.
- Fabrika ayarlarına dönüş (panelde tek tıklık bir düğme olarak planlanıyor).

## İçindekiler

- [Arka plan](#arka-plan)
- [Özellikler](#özellikler)
- [Nasıl çalışır](#nasıl-çalışır)
- [Desteklenen donanım](#desteklenen-donanım)
- [Kurulum](#kurulum)
- [Kullanım](#kullanım)
- [Yol haritası](#yol-haritası)
- [Katkı](#katkı)
- [Teşekkürler](#teşekkürler)
- [Lisans](#lisans)

## Arka plan

Undervolt ve hız ayarı genellikle elle yapılır: bir değer değiştirilir, yük testi çalıştırılır, beklenir ve tekrarlanır. Her çip farklı davrandığı için bir bilgisayarda çalışan değerler başka bir bilgisayara aktarılamaz. Süreç sabır ister ve kararsızlık çoğu zaman ağır yük testlerinde değil, hafif yükte ya da boştayken ortaya çıkar.

AI Tuner, bu deneme-yanılma döngüsünü bir dil modeline devretmek, donanım erişimini ise sabit sınırları olan ayrı bir servisin arkasında tutmak üzere tasarlanıyor. Ayar sürecinin hızlı olması amaçlanmaz; saatler ya da günler sürebilir.

## Özellikler

- **Üç hedef:** *Serin ve sessiz*, *Serin ama performanslı*, *Sınırları zorla*. — Planlandı
- **Resmî olarak izin verilen her ayar:** yapay zekânın, üreticinin resmî olarak izin verdiği her ayarla çalışması amaçlanır: güç sınırları, hız sınırları, voltaj/frekans eğrisi kaydırmaları ve fan denetimi. Her hedef ayarları fabrika değerlerinin altına indirebilir; fabrika değerlerinin üstüne yalnızca *Sınırları zorla* çıkabilir, o da yalnızca resmî olarak izin verilen aralıklar içinde. — Planlandı
- **İki test zamanı:** normal kullanım sırasında ya da yalnızca bilgisayar boştayken. — Planlandı
- **Dil modelinin verdiği kararlar:** model kendi takip planını sabit bir JSON biçiminde yazar ve günceller; ürettiği her sayı donanıma ulaşmadan önce denetlenir. — Planlandı
- **Kendi modelinizi kullanın:** kendi API anahtarınızla OpenRouter ya da Groq üzerinden bağlanın. — Planlandı
- **Her hedefte kararlılık:** amaç her zaman çökmeyen bir ayardır; bulunan her sınırdan bir pay bırakılarak geri çekilinir. — Planlandı
- **Çekirdek başına işlemci testi:** ağır yük, hafif yük ve boşta bekleme dönüşümlü uygulanır. — Planlandı
- **Kalıcılık:** bulunan en iyi ayar her açılışta yeniden uygulanır. — Planlandı
- **Karar geçmişi:** her değişiklik gerekçesiyle kaydedilir. — Planlandı
- **Modüler yapı:** yeni donanım aileleri, işletim sistemleri ve yapay zekâ sağlayıcıları ayrı modüller olarak eklenir. — Planlandı

## Nasıl çalışır

AI Tuner'ın üç süreçten oluşması planlanıyor:

- **Donanım servisi** (`aituner-hwd`): ağ erişimi olmayan, root yetkisiyle çalışacak bir sistem servisi; donanım ayarlarını okuyup yazacak ve bütün güvenlik sınırlarını uygulayacak.
- **Beyin** (`aituner-brain`): ölçümleri toplayacak, yük testlerini çalıştıracak ve dil modeliyle konuşacak bir kullanıcı servisi.
- **Panel** (`aituner-panel`): hedef seçmek, ilerlemeyi izlemek ve fabrika ayarlarına dönmek için görev çubuğu simgeli bir masaüstü uygulaması.

## Desteklenen donanım

İlk sürüm için planlananlar:

- **İşlemci:** AMD Ryzen 7000 ve 9000 serisi masaüstü işlemciler.
- **Ekran kartı:** NVIDIA ekran kartları.
- **İşletim sistemi:** Linux. Windows desteği daha sonra planlanıyor.

## Kurulum

Henüz paket ya da sürüm yok. Mevcut kodu kaynaktan derleyebilirsiniz.

Gereksinim: Rust 1.88 ya da daha yenisi. Proje, Rust'ın 2024 dil sürümünü (edition 2024) kullanır.

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

Derleme `target/debug/` altında üç program üretir: `aituner-hwd`, `aituner-hwctl` ve `aituner-stress`. Bunları benzetimle çalıştırmak için [Kullanım](#kullanım) bölümüne bakın.

## Kullanım

Henüz son kullanıcıya yönelik bir kullanım yok. Geliştiriciler donanım servisini yerleşik benzetim donanımıyla çalıştırabilir.

### Benzetimle çalıştırma

Donanım servisini örnek yapılandırmayla başlatın. Soket ve durum dosyaları `/tmp/aituner-sim` altına yazılır, bu yüzden root yetkisi gerekmez. Örnek, Linux platform desteğini kapatır (`platform = "none"`); böylece benzetim çalışması gerçek sistemin günlüğüne, uyku yönetimine ya da bekçisine dokunmaz:

```sh
cargo run -p aituner-hwd -- --config examples/hwd-sim.toml
```

Başka bir terminalde `aituner-hwctl` ile istek gönderin. Bir ayar uygulamadan önce hedef seçin:

```sh
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock status
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock goal cool_performance
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock apply cpu.co.core3=-5
```

Her komut yanıtı tek satırlık JSON olarak yazar; servis isteği reddederse çıkış kodu 1 olur. `--help` bütün komutları listeler. Servisi Ctrl+C ile durdurun. Fabrika değerlerinden yeniden başlamak için `/tmp/aituner-sim` dizinini silin.

### İşlemci yükü çalıştırma

`aituner-stress`, doğrulamalı bir yükü belirtilen saniye boyunca çalıştırır ve tur sayısı ile varsa uyuşmazlıkları içeren tek satırlık JSON rapor yazar. Yükler: `single-core-light`, `single-core-heavy`, `all-core-heavy` (`--cpu` ile tek çekirdek, yoksa hepsi), `transitions` (`--period-ms` ister) ve `idle`:

```sh
cargo run -p aituner-stress -- single-core-light --seconds 5 --cpu 0
cargo run -p aituner-stress -- all-core-heavy --seconds 5
```

Bir sonuç yanlışsa ya da yük seçilen işlemci çekirdeklerine sabitlenemezse çıkış kodu 1, eksik seçenek ya da var olmayan işlemci gibi kullanım hatalarında 2 olur. `--seconds` 1 ile 86400 arasını kabul eder.

Bu sürüm gerçek donanıma hiçbir zaman ayar yazmaz: ayarlar yalnızca benzetime gider. Gerçek sistemde yaptığı tek değişiklikler, çalışırken tuttuğu geçici uyku kilidi ve isteğe bağlı bekçi anahtarını açtıysanız bekçiyi kurmaktır (anahtarı çevirdiğinizde ve her servis başlangıcında). Anahtarı kapatmak systemd'nin çalışma zamanı bekçisini 0'a çeker; systemd'de kendiniz kurduğunuz bir çalışma zamanı bekçisi varsa o da durur. Bekçi "durdurulamaz" ayarıyla çalışıyorsa hiçbir şey değiştirilmez, bunun yerine yeniden başlatma gerekir.

## Yol haritası

| Aşama | Durum |
|---|---|
| Temel ve donanım servisi | Sürüyor |
| Linux platform desteği ve yük testleri | Tamamlandı |
| Yapay zekâ katmanı ve beyin | Planlandı |
| Ryzen modülü | Planlandı |
| NVIDIA modülü | Planlandı |
| Panel | Planlandı |
| Kurulum ve yayın | Planlandı |

## Katkı

Proje erken aşamada. Hata bildirmek ya da bir tartışma başlatmak için lütfen [bir issue açın](https://github.com/hazarute/ai-tuner/issues).

## Teşekkürler

- [LACT](https://github.com/ilya-zlobintsev/LACT) (MIT): yetkili servis ile kullanıcı arayüzünün ayrılmasına ve NVIDIA voltaj/frekans eğrisinin ele alınmasına yön veriyor.
- [zensmu](https://github.com/brauliobo/zensmu) (MIT): Ryzen güvenlik önlemlerine, çökme korumasına ve yazma doğrulamasına yön veriyor.
- [ryzen_smu](https://github.com/amkillam/ryzen_smu) (GPL-2.0): planlanan Ryzen modülü onu ayrıca kurulan bir çekirdek modülü olarak kullanacak.
- [ZenStates-Core](https://github.com/irusanov/ZenStates-Core) (GPL-3.0): planlanan Ryzen modülü ondan yalnızca SMU komut numaralarını, birlikte çalışabilirlik bilgisi olarak kullanacak; kod alınmaz.
- [CoreCycler](https://github.com/sp00n/CoreCycler) (CC BY-NC-SA 4.0): çekirdek başına kararlılık testi yaklaşımı, planlanan işlemci testlerine yön veriyor; kod alınmaz.

## Lisans

[MIT](LICENSE)
