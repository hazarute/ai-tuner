# AI Tuner

[English](README.md) | Türkçe

Linux için dil modeli yönetimli, kendi kendine öğrenen işlemci ve ekran kartı undervolt ve hız ayarlayıcısı.

AI Tuner, işlemciniz ve ekran kartınız için kararlı undervolt ve hız ayarlarını elle deneme-yanılma yapmadan bulmayı amaçlar. Siz bir hedef seçeceksiniz, seçtiğiniz dil modeli de sıradaki ayarın hangisi olacağına, ne kadar değişeceğine ve ne zaman durulacağına karar verecek; sistem bu şekilde tasarlanıyor. Ayrı ve yetkili bir servisin her değişikliği kararlılıktan uzaklaşan yönde küçük ve sınırlı adımlarla uygulaması (kararlılığa doğru bir hareket sınırlanmaz; düşürülmüş bir güç, akım, sıcaklık ya da boost sınırını fabrika değerine kadar geri vermek de sınırlanmaz), her değeri sabit güvenlik sınırlarına karşı denetlemesi ve kararlılıktan şüphe edildiğinde bilinen son güvenli ayarlara dönmesi planlanıyor.

## Proje durumu

**Erken geliştirme aşamasında, son kullanıcıya hazır değil.** Ayar döngüsü benzetim bilgisayarda çalışıyor. Gerçek donanımda henüz baştan sona bir ayar denemesi yapılmadı; orada denenmiş ya da güvenli saymayın.

| Parça | Durum |
|---|---|
| Donanım servisi ve güvenlik sınırları | Çalışıyor, benzetimde test edildi |
| Beyin (dil modelinin kararları, testler, geçmiş) | Benzetimde çalışıyor, OpenRouter ile denendi |
| AMD Ryzen ve anakart fan modülleri | Yazıldı, gerçek donanımda baştan sona denenmedi |
| NVIDIA modülü, masaüstü paneli, kurulum aracı | Başlanmadı |

- **Onayınız olmadan gerçek donanıma hiçbir ayar yazılmaz.** Tek istisnalar ayarları fabrika değerine döndürür: sizin istediğiniz fabrika ayarına dönüş ve aşırı ısınmada yavaşlatılmış fanlar.
- **Dil modeli ücretlidir.** Kendi API anahtarınızı kullanırsınız; günlük çağrı sınırı her zaman geçerlidir, aylık bütçe de koyabilirsiniz.
- **Dışarıya az şey gider.** Modele özetlenmiş ölçümler ve ayarlar gönderilir; kullanıcı adınız, bilgisayar adınız, günlükler ve API anahtarınız gönderilmez.

Ayarlanabilen donanım için [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md), her parçanın nasıl davrandığı için [TECHNICAL_DETAILS.tr.md](TECHNICAL_DETAILS.tr.md) dosyasına bakın.

## Güvenlik uyarısı

Undervolt yapmak, hız ya da güç sınırlarını ve fan eğrilerini değiştirmek sistemi kararsız ya da daha sıcak hâle getirebilir: uygulamalar kapanabilir, sistem donabilir ya da yeniden başlayabilir, kaydedilmemiş işler kaybolabilir. Fan eğrileri yalnızca bilgisayarın işlemcisi desteklenen listede olduğunda sunulur; başka bir işlemcide ya da kimliği okunamayan bir işlemcide fanlar yalnız izlenir ve onlara hiçbir şey yazılmaz. Fan yazma yolu henüz gerçek bir çipte denenmedi ve daha yavaş bir fan parçaların daha sıcak çalışmasına yol açabilir; yalnızca yazılabilir her eğrinin izlediği sıcaklık algılayıcısı ve işlemci sıcaklığı 97 °C'ye karşı izlenir; bir anakart algılayıcısını izleyen eğri, işlemci sıcakken bile bu sınırı hiç görmeyebilir. Bu yazılım hiçbir garanti vermez (bkz. [Lisans](#lisans)). Kullanım sorumluluğu size aittir.

AMD, Curve Optimizer dahil Precision Boost Overdrive ayarlarını hız aşırtma (overclock) sayar; bu, işlemcinizin garantisini etkileyebilir. Kullanmadan önce donanım üreticinizin garanti koşullarına bakın.

Linux'ta Ryzen ayarları donanım yazılımına (firmware) kaydedilmez; bilgisayar yeniden başlatılınca sıfırlanır. `hwmon` üzerinden yazılan anakart fan eğrilerinin yeniden başlatmadan sonra kalıp kalmadığı doğrulanmadı.

Güvenlik katmanları. Donanım servisinde uygulandılar ve benzetim ile sahte donanım ağaçları üzerinde test edildiler; henüz gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı:

- Donanım servisinin uyguladığı, dil modelinin aşamayacağı kesin sınırlar.
- Bir ayarın kararlılıktan uzaklaşan yönde tek adımda ne kadar değişebileceğine üst sınır (kararlılığa doğru hareket sınırlanmaz; düşürülmüş bir güç, akım, sıcaklık ya da boost sınırını fabrika değerine kadar geri vermek de sınırlanmaz).
- Her yazılan değerin geri okunarak doğrulanması.
- Bir eşik aşıldığında test edilen ayarı geri alan sıcaklık bekçisi.
- Açılışta çökme algılama: çökme sırasında test edilmekte olan ayar başarısız sayılır ve bilinen son güvenli ayarlar geri yüklenir.
- Fabrika ayarlarına dönüş (panelde tek tıklık bir düğme olarak planlanıyor).

## İçindekiler

- [Arka plan](#arka-plan)
- [Özellikler](#özellikler)
- [Nasıl çalışır](#nasıl-çalışır)
- [Sınırlar nasıl denenir](#sınırlar-nasıl-denenir)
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

- **Üç hedef:** *Serin ve sessiz*, *Serin ama performanslı*, *En yüksek performans*. — Beyin bunları kabul eder ve benzetimle çalışır; Ryzen ve Nuvoton fanları için gerçek donanım modülleri vardır, ancak henüz gerçek donanımda uçtan uca deneme yapılmadı
- **Resmî olarak izin verilen her ayar:** yapay zekânın, üreticinin resmî olarak izin verdiği her ayarla çalışması amaçlanır: güç sınırları, hız sınırları, voltaj/frekans eğrisi kaydırmaları ve fan denetimi. Güç, akım ve sıcaklık sınırları hiçbir hedefte fabrikanın üstüne çıkmaz. Boost yalnızca *En yüksek performans* altında, adım adım fabrikanın üstüne çıkabilir. Bu hedef de fabrikanın güç, akım ve sıcaklık sınırları içinde kalır; fabrika üstü boost yalnızca testler bilgisayar boştayken çalıştığında denenir. Fanlar her hedefte fabrikadan hızlı çalışabilir, Curve Optimizer kararlılık için biraz yükseltilebilir. — `aituner-hwd` ve desteklenen Ryzen/fan modüllerinde uygulandı (bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)); NVIDIA ve ölçülmemiş Ryzen yazma yolları kapalı ya da planlandı
- **İki test zamanı:** normal kullanım sırasında ya da yalnızca bilgisayar boştayken. Gerçek donanımda düşük sınır denemeleri ikisinde de siz uzaklaşana kadar bekler ([sınırlar nasıl denenir](#sınırlar-nasıl-denenir)). — Beyin ikisini de benzetimle destekler; gerçek donanım modülleri vardır, ancak henüz gerçek donanımda uçtan uca deneme yapılmadı
- **Dil modelinin verdiği kararlar:** model kendi takip planını sabit bir JSON biçiminde yazar ve günceller; ürettiği her sayı donanıma ulaşmadan önce denetlenir. — Beyinde benzetimle çalışıyor; OpenRouter ile benzetim üzerinde denendi
- **Kendi modelinizi kullanın:** kendi API anahtarınızla OpenRouter ya da Groq üzerinden bağlanın. — Beyin tarafı benzetimle çalışıyor ve OpenRouter ile denendi; otomatik HTTP testleri yalnızca yerel bir sahte sunucu kullanır ve gerçek bir sağlayıcıyı çağırmaz
- **Her hedefte kararlılık:** amaç her zaman çökmeyen bir ayardır; bulunan her sınırdan bir pay bırakılarak geri çekilinir. — `aituner-hwd` (başarısızlık payı) ve beyinde uygulandı; gerçek donanımda uçtan uca denenmedi
- **Çekirdek başına işlemci testi:** ağır yük, hafif yük ve boşta bekleme dönüşümlü uygulanır. — Beyinde `aituner-stress`'in doğrulamalı yükleriyle uygulandı; yalnızca benzetimle çalıştırıldı
- **Kalıcılık:** bulunan en iyi ayar her açılışta yeniden uygulanır. — `aituner-hwd` içinde uygulandı; henüz paketlenmiş servis yok
- **Karar geçmişi:** her değişiklik gerekçesiyle kaydedilir. — Beynin geçmiş veritabanında uygulandı; onu okuyacak panel henüz yok
- **Modüler yapı:** yeni donanım aileleri, işletim sistemleri ve yapay zekâ sağlayıcıları ayrı modüller olarak eklenir. — Ayrı paketler olarak uygulandı; eksik olan paketlenmiş servis ve paneldir

## Nasıl çalışır

AI Tuner'ın üç süreçten oluşması planlanıyor:

- **Donanım servisi** (`aituner-hwd`): ağ erişimi olmayan, root yetkisiyle çalışan bir sistem servisi; desteklenen donanımda (`hardware = "auto"`) ya da `[hardware.sim]` ile yerleşik benzetim üzerinde ayarları okuyup yazar ve bütün güvenlik sınırlarını uygular; henüz servis olarak paketlenmedi.
- **Beyin** (`aituner-brain`): ölçümleri toplayan, yük testlerini çalıştıran ve dil modeliyle konuşan bir kullanıcı servisi. Var ve benzetimle çalışıyor; servis olarak kurulmuyor.
- **Panel** (`aituner-panel`): hedef seçmek, ilerlemeyi izlemek ve fabrika ayarlarına dönmek için görev çubuğu simgeli bir masaüstü uygulaması.

## Sınırlar nasıl denenir

Daha düşük güç, akım ve sıcaklık sınırları (ve daha düşük bir boost sınırı), hızdan biraz vererek daha serin ve sessiz bir bilgisayar sağlar. Gerçek donanımda şöyle denenirler; benzetim bunları öteki ayarlar gibi dener.

- **Deneme sizin uzaklaşmanızı bekler.** Yeni değer işlemciye yalnızca bilgisayarı kullanmadığınız sırada ya da `aituner-brainctl test-now` ile testi istediğinizde yazılır. Bu iki test zamanında da böyledir. Dönerseniz değer geri alınır; bitmiş test koşuları, başka bir şey değişmedikçe yine sayılır (bilgisayar yeniden başlatılırsa hızın yeniden ölçülmesi gerekebilir) ve kalanı bir sonraki uzaklaşmanızı bekler. Testler yalnız boştayken yapılıyorsa undervolt denemeleri de biten koşularını aynı biçimde korur; bir undervolt değeri, modelin planı ne isterse istesin, ancak değişen her çekirdekte hafif, ağır ve dönüşümlü yükü, bütün çekirdeklerde de ağır yükü geçtikten sonra korunur.
- **Hız ölçülür.** Program kendi test yüklerini fabrika ayarlarında ve bir kez de yeni değerle çalıştırıp ikisini karşılaştırır.
- **Ne kadar yavaşlamanın kabul edileceğini dil modeli söyler.** Yalnızca *Serin ve sessiz* hedefinde yüzde 3'ten fazlasını kabul edebilir; öteki hedeflerde sınır her zaman yüzde 3'tür (sabit bir tahmin; gerçek donanımda henüz ölçülmedi). Bundan fazlasına mal olan daha düşük bir değer geri alınır ve rakamlar modele bildirilir.
- **Hedefi değiştirince düşük sınır yerinde kalır.** Yalnızca daha yüksek bir değerin denemesi geçerse yeniden yükselir; o deneme de siz uzaklaşana (ya da `test-now` diyene) kadar bekler. Çünkü bir değer ancak programın yükü altında çalıştıktan sonra korunur ve daha fazla güç, korunan bir undervolt için daha fazla ısı ve akım demektir. `aituner-hwctl factory-reset` her şeyi hemen geri getirir.
- **Çökmeden sonra program kendiliğinden geri çekilir.** Hiçbir şey denenmezken, olağan kullanımda bilgisayar çökerse her undervolt ve yükseltilmiş boost sınırı, modele yeniden sorulmadan bir adım geri alınır. Elektrik kesintisi de aynı görünür ve aynı sonucu verir. Bu, ayarlamayı durdurduğunuzda da geçerlidir: beyin yeniden çalışır çalışmaz değerler geri alınır, `aituner-brainctl status` bunu söyler ve ayarlama durdurulmuş kalır. Ayarlama durdurulmuşken, bilgisayarı çökertmeyen donanım hatalarına bakılmaz.

Tek bir Ryzen 7 9700X'te 2026-12-22 tarihinde ölçülen: düşürülmüş güç sınırı yük altında tutuldu ve bir uykudan sonra yine işlemcideydi (servis uyanınca yeniden yazar). Ölçülmeyenler: yük altında akım ve sıcaklık sınırları, yükseltilmiş bir boost sınırının ne kazandırdığı ve başka işlemciler ya da PM tablosu sürümleri. Rakamlar [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md) dosyasında. Gerçek donanımda henüz baştan sona bir ayar denemesi yapılmadı.

## Desteklenen donanım

Desteklenen işlemcilerin, algılayıcı çiplerin, açık yazma yollarının, yalnız izleme kipindeki donanımların ve güvenlik kurallarının tam listesi için bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md).

## Kurulum

Henüz paket ya da sürüm yok. Mevcut kodu kaynaktan derleyebilirsiniz.

Gereksinim: Rust 1.88 ya da daha yenisi. Proje, Rust'ın 2024 dil sürümünü (edition 2024) kullanır.

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

Derleme `target/debug/` altında varsayılan beş program üretir: `aituner-hwd`, `aituner-hwctl`, `aituner-brain`, `aituner-brainctl` ve `aituner-stress`. `aituner-hw-ryzen-zen45` ya da `aituner-hw-hwmon-fan` için `--features probe` ile derlendiğinde isteğe bağlı salt okunur ölçüm araçları `aituner-ryzen-probe` ve `aituner-fan-probe` de üretilir. Servisleri benzetimle çalıştırmak için [Kullanım](#kullanım) bölümüne bakın.

## Kullanım

Henüz son kullanıcıya yönelik bir kullanım yok. Geliştiriciler donanım servisini ve yanında beyni yerleşik benzetim donanımıyla çalıştırabilir.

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

Her komut yanıtı tek satırlık JSON olarak yazar; servis isteği reddederse çıkış kodu 1 olur (`accept-risk` önce uyarı metnini yazar ve onay ister). `--help` bütün komutları listeler. Servisi Ctrl+C ile durdurun. Fabrika değerlerinden yeniden başlamak için `/tmp/aituner-sim` dizinini silin.

### Beyni benzetimle çalıştırma

Üç terminal kullanın. Birincisinde donanım servisini yukarıdaki gibi başlatın. İkincisinde beyni, o servisin soketini gösteren örnek yapılandırmayla başlatın; beyin kendi soketini ve geçmişini yine `/tmp/aituner-sim` altında tutar:

```sh
cargo run -p aituner-brain -- --config examples/brain-sim.toml
```

Üçüncüsünde `aituner-brainctl` ile konuşun:

```sh
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock status
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock start --goal cool-quiet --mode normal-use
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock status
```

Yeni ya da durdurulmuş bir veri dizininde ilk `status` `stage: stopped` gösterir; daha önce başlattığınız bir oturum yeniden başlatmadan sonra sürer. `start` sonrasında örnek çalışma `stage: waiting` ve `waiting for: no_api_key` gösterir: örnek `platform = "none"` ile anahtarlığı kapatır, dolayısıyla beynin kullanacağı bir anahtar yoktur ve hiçbir modele çağrı yapılmaz. Örnekteki `model = "openrouter/auto"` yalnızca bir yer tutucudur. Daha ileri gitmek gerçek bir adımdır: `platform = "auto"` (anahtarlıklı bir masaüstü oturumu gerekir) ve `set-key` ile kaydedilmiş bir anahtarla beyin, bu otomatik yönlendirmeli modelle sağlayıcıya gerçek, ücretli çağrılar yapar. Önce `monthly_budget_usd` ayarlayın (`max_calls_per_day` değerine de bakın) ve modeli kendiniz seçin. Beyin testleri çalıştırmaya başladığında, donanım ayarları benzetim olsa bile, bu testler bilgisayarınızın işlemcisine gerçek yük bindirir. Örnek hiçbir zaman gerçek bir sağlayıcıya ulaşmaz.

Beyni Ctrl+C ile durdurun: soket dosyasını siler ve 0 koduyla çıkar. Sonra donanım servisini de aynı şekilde durdurun. Aynı veri dizinini kullanan ikinci bir beyin, ilki çalışırken başlamayı reddeder.

### İşlemci yükü çalıştırma

`aituner-stress`, doğrulamalı bir yükü belirtilen saniye boyunca çalıştırır ve tur sayısı ile varsa uyuşmazlıkları içeren tek satırlık JSON rapor yazar. Yükler: `single-core-light`, `single-core-heavy`, `all-core-heavy` (`--cpu` ile tek çekirdek, yoksa hepsi), `transitions` (`--period-ms` ister) ve `idle`:

```sh
cargo run -p aituner-stress -- single-core-light --seconds 5 --cpu 0
cargo run -p aituner-stress -- all-core-heavy --seconds 5
```

Bir sonuç yanlışsa ya da yük seçilen işlemci çekirdeklerine sabitlenemezse çıkış kodu 1, eksik seçenek ya da var olmayan işlemci gibi kullanım hatalarında 2 olur. `--seconds` 1 ile 86400 arasını kabul eder.

Benzetim örneği (`examples/hwd-sim.toml`) ayarları yalnızca benzetime yazar. Desteklenen sistemlerde `hardware = "auto"` gerçek donanımı hedefler; root yetkisi ve `aituner-hwctl accept-risk` ile açık kullanıcı risk onayı gerektirir (henüz paketlenmedi ve gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı — bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)). `platform = "auto"` ile donanım servisinin gerçek sistemde yaptığı diğer değişiklikler: çalışırken tuttuğu geçici uyku kilidi ve isteğe bağlı bekçi anahtarını açtıysanız bekçiyi kurmaktır (anahtarı çevirdiğinizde ve her servis başlangıcında). Anahtarı kapatmak systemd'nin çalışma zamanı bekçisini 0'a çeker; systemd'de kendiniz kurduğunuz bir çalışma zamanı bekçisi varsa o da durur. Bekçi "durdurulamaz" ayarıyla çalışıyorsa hiçbir şey değiştirilmez, bunun yerine yeniden başlatma gerekir. `platform = "auto"` ile beyin ayrıca `idle-only` testleri sırasında, `normal-use` kipinde yalnızca siz uzaktayken çalışan testler sırasında (sınır denemeleri, korunan Curve Optimizer değerlerinin yeniden sınanması ve ertelenmiş denemelerin otomatik boşta sınamaları) ve `aituner-brainctl test-now` ile istediğiniz bir test sırasında sistemden uykuya geçmemesini ister, `aituner-brainctl set-key` gerçek anahtarlığa yazar (anahtarlığı açma ya da oluşturma penceresi çıkabilir) ve beynin testleri gerçek işlemci yükü bindirir; bunların hiçbiri ayar yazmaz.

## Yol haritası

| Aşama | Durum |
|---|---|
| Temel ve donanım servisi | Sürüyor |
| Linux platform desteği ve yük testleri | Tamamlandı |
| Yapay zekâ katmanı ve beyin | Yazıldı ve benzetimle test edildi; OpenRouter ile benzetim üzerinde denendi |
| Ryzen modülü | Granite Ridge CO, boost, güç, akım ve sıcaklık sınırları ile Raphael izleme için uygulandı; henüz gerçek donanımda uçtan uca deneme yok |
| Anakart fan modülü | Nuvoton Smart Fan IV (`hwmon`) için uygulandı; henüz gerçek donanımda uçtan uca deneme yok |
| NVIDIA modülü | Planlandı |
| Panel | Planlandı |
| Kurulum ve yayın | Planlandı |

## Katkı

Proje erken aşamada. Hata bildirmek ya da bir tartışma başlatmak için lütfen [bir issue açın](https://github.com/hazarute/ai-tuner/issues).

## Teşekkürler

- [LACT](https://github.com/ilya-zlobintsev/LACT) (MIT): yetkili servis ile kullanıcı arayüzünün ayrılmasına ve NVIDIA voltaj/frekans eğrisinin ele alınmasına yön veriyor.
- [zensmu](https://github.com/brauliobo/zensmu) (MIT): Ryzen güvenlik önlemlerine, çökme korumasına ve yazma doğrulamasına yön veriyor.
- [ryzen_smu](https://github.com/amkillam/ryzen_smu) (GPL-2.0): Ryzen modülü onu ayrıca kurulan bir çekirdek modülü olarak kullanır.
- [ZenStates-Core](https://github.com/irusanov/ZenStates-Core) (GPL-3.0): Ryzen modülü ondan yalnızca SMU komut numaralarını, SMN sigorta adreslerini ve sigorta yazmaçlarının bit alanlarını, birlikte çalışabilirlik bilgisi olarak kullanır; kod alınmaz.
- [CoreCycler](https://github.com/sp00n/CoreCycler) (CC BY-NC-SA 4.0): çekirdek başına kararlılık testi yaklaşımı, işlemci testlerine yön veriyor; kod alınmaz.

## Lisans

[MIT](LICENSE)
