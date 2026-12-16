# Desteklenen Donanım

[English](SUPPORTED_HARDWARE.md) | Türkçe

[README'ye dön](README.tr.md)

> **Durum ve güvenlik bildirimi:** Henüz gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı. Gerçek donanımda ayarlamayı denenmiş, kararlı ya da güvenli saymayın.
>
> `aituner-hwd`, `aituner-hwctl accept-risk` ile kaydedilmiş açık risk onayı olmadan gerçek donanıma hiçbir şey yazmaz. Yalnızca **iki istisna**, risk onayı olmadan yalnızca saklanan fabrika değerlerini yazabilir:
>
> 1. `aituner-hwctl factory-reset`
> 2. **Ölçülmüş** bir aşırı ısınma durumunda soğutma düğmelerinin saklanan fabrika değerlerine döndürülmesi (okunamayan sıcaklık bu istisnadan yararlanmaz).

Donanım desteği işlemci ailesi, düğme ailesi ve algılayıcı çip başına açılır. **Listede olmayan donanım yalnız izlenir.**

## İşletim sistemi

- **Linux** (`aituner-platform-linux`): desteklenir.
- Diğer işletim sistemleri desteklenmez.

## AMD Ryzen masaüstü işlemciler (`aituner-hw-ryzen-zen45`)

Ryzen desteği ayrıca kurulan [`ryzen_smu`](https://github.com/amkillam/ryzen_smu) çekirdek modülünü gerektirir. Sürücü yoksa ya da beklenen kod adını bildirmezse modül salt okunur çalışır (yalnız izleme).

### AMD Ryzen 9000 serisi masaüstü (Zen 5, Granite Ridge — CPUID aile `0x1A`, model `0x44`)

`ryzen_smu` `codename` `23` gerektirir.

- **X3D olmayan modeller — varsayılan derlemelerde açık yazma yolları:**
  - **Çekirdek başına Curve Optimizer (`cpu.co.coreN`):** yalnızca işletim sistemi işlemci topolojisi SMU CCD ve çekirdek-devre-dışı sigorta (fuse) haritasıyla eşleştiğinde (herhangi bir etkin CCD'de devre dışı çekirdek yuvası varsa yuva yoklaması da geçtiğinde) ve tüm çekirdekler donanım aralığında (`-50`..=`+50`) okunabildiğinde sunulur.
  - **Yalnızca aşağı yönde boost hız sınırı (`cpu.boost_limit_mhz`):** temiz açılışta okunan fabrika değerinin altına düşürülebilir (ve en çok fabrika değerine geri çıkarılabilir); hiçbir zaman fabrikanın üstüne çıkarılmaz (boost sınırı donanım aralığında `2000`..=`6500` MHz okunabildiğinde sunulur).
- **Granite Ridge X3D modelleri (model adı `X3D` içerir):**
  - **Curve Optimizer (`cpu.co.coreN`) kapalıdır** (sunulmaz).
  - **Yalnızca aşağı yönde boost hız sınırı (`cpu.boost_limit_mhz`, hiçbir zaman fabrika üstü değil):** mevcut kod tarafından `ryzen_smu` sürücüsü mevcut olduğunda (`codename` `23`) ve boost sınırı donanım aralığında (`2000`..=`6500` MHz) okunabildiğinde sunulur.
- **Varsayılan derlemelerde kapalı olanlar (yazma yolları henüz gerçek donanımda ölçülmedi):**
  - `cpu.boost_limit_mhz` değerini fabrikanın üstüne çıkarma
  - Güç ve akım sınırlarını düşürme (`cpu.ppt_w` / PPT, `cpu.tdc_a` / TDC, `cpu.edc_a` / EDC)
  - Sıcaklık sınırını düşürme (`cpu.temp_limit_c` / Tctl)
  - Not: PM tablosuna dayalı sınırlar (`PPT`, `TDC`, `EDC`, `Tctl`) ayrıca doğrulanmış bir PM tablosu sürümü gerektirir.
- **Hiç yapılmayanlar (hiçbir hedefte):**
  - Güç ya da akım sınırlarını (`PPT`, `TDC`, `EDC`) temiz açılışta okunan fabrika değerinin üstüne çıkarma
  - Sıcaklık sınırını (`Tctl`) temiz açılışta okunan fabrika değerinin üstüne çıkarma
  - PBO çarpanına (PBO scalar) dokunma (hiç sunulmaz, okunmaz, yazılmaz)

### AMD Ryzen 7000 serisi masaüstü (Zen 4, Raphael — CPUID aile `0x19`, model `0x61`, Raphael X3D dahil)

- **Yalnız izleme** (yalnızca telemetri; hiçbir yazma yolu açık değildir).
- **Nedeni:** SMU yazma komut yolları ve PM tablosu yerleşimleri henüz gerçek donanımda ölçülmedi.

## Anakart fanları (`aituner-hw-hwmon-fan`, Linux `hwmon`)

- **Yazılabilir fan eğrileri:** yalnızca Nuvoton Smart Fan IV algılayıcı çipleri:
  - `nct6775`, `nct6776`, `nct6779`, `nct6791`, `nct6792`, `nct6793`, `nct6795`, `nct6796`, `nct6797`, `nct6798`, `nct6799`.
  - Bir kanal yalnızca şu koşullarda yazılabilirdir:
    - algılayıcı çip adı sistemde benzersizse (aynı `name` değerini paylaşan çipler, `hwmon` dizin numaraları açılışlar arasında değişebildiği için salt okunur kalır),
    - kanal otomatik çok noktalı eğri kipindeyse (`pwmN_enable = 5`),
    - okunabilir bir sıcaklık kaynağına sahipse (`pwmN_temp_sel`, okunabilir bir `tempM_input` dosyasına işaret ediyorsa),
    - eğride azalmayan sıcaklıklara sahip en az 3 nokta varsa ve
    - tüm ara eğri noktası PWM dosyaları (`pwmN_auto_point1_pwm` ile `pwmN_auto_point(L-1)_pwm` arası) sahip tarafından yazılabiliyorsa.
  - **Yazma sınırları ve güvenlik:**
    - Yalnızca ara eğri noktalarının PWM değerleri (`1..N-1`) yazılır. Son eğri noktası, fan denetim kipi, sıcaklık kaynağı, nokta sıcaklıkları ve elle PWM değeri hiçbir zaman değiştirilmez.
    - Sonraki noktanın sıcaklığına göre sıcaklık tabanlı bir en düşük hız tabanı (`floor_pwm`) uygulanır (sıfır devir durdurmaya yalnızca fabrika eğrisinin zaten durduğu ve sonraki noktanın sıcaklığının en çok 45 °C olduğu eğri noktalarında izin verilir).
    - Ölçülmüş bir aşırı ısınma durumunda soğutma düğmeleri saklanan fabrika değerlerine döndürülür (risk onayı olmadan bile).
- **Diğer tüm algılayıcı çipler ve kanallar:** salt okunur (yalnızca fan RPM izlemesi).

## NVIDIA ekran kartları

- **Henüz yok.** Eklendiğinde güvenli çalışma aralıklarını sürücü bildirecektir.

## Listede olmayan donanım

Listede olmayan donanım yalnız izlenir.
