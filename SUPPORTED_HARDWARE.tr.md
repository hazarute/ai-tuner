# Desteklenen Donanım

[English](SUPPORTED_HARDWARE.md) | Türkçe

[README'ye dön](README.tr.md)

> **Durum ve güvenlik bildirimi:** Henüz gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı. Gerçek donanımda ayarlamayı denenmiş, kararlı ya da güvenli saymayın.
>
> `aituner-hwd`, `aituner-hwctl accept-risk` ile kaydedilmiş açık risk onayı olmadan gerçek donanıma hiçbir ayar değeri yazmaz. (İsteğe bağlı donanım bekçisi anahtarı `aituner-hwctl watchdog on` bir ayar değeri değildir ve bu onayı gerektirmez.) Yalnızca **iki istisna**, risk onayı olmadan yalnızca saklanan fabrika değerlerini yazabilir:
>
> 1. `aituner-hwctl factory-reset`
> 2. **Ölçülmüş** bir aşırı ısınma durumunda fabrikadan yavaş çalışan soğutma düğmelerinin saklanan fabrika değerlerine döndürülmesi (okunamayan sıcaklık bu istisnadan yararlanmaz).

Donanım desteği işlemci ailesi, düğme ailesi ve algılayıcı çip başına açılır. **Listede olmayan bir işlemci ya da ekran kartı ne ayarlanır ne okunur** (ondan sıcaklık, hız ya da güç alınmaz ve kendi sıcaklık sınırı olmaz). **Anakart fan eğrileri işlemciyi izler**: işlemcisi listede olmayan ya da tanınamayan bir bilgisayarda fanlar yalnız izlenir ve hiçbir fan eğrisi yazılmaz (bkz. fan bölümü).

## İşletim sistemi

- **Linux** (`aituner-platform-linux`): desteklenir.
- Diğer işletim sistemleri desteklenmez.

## AMD Ryzen masaüstü işlemciler (`aituner-hw-ryzen-zen45`)

Ryzen desteği ayrıca kurulan [`ryzen_smu`](https://github.com/amkillam/ryzen_smu) çekirdek modülünü gerektirir. Sürücü yoksa ya da beklenen kod adını bildirmezse modül salt okunur çalışır (yalnız izleme).

### AMD Ryzen 9000 serisi masaüstü (Zen 5, Granite Ridge — CPUID aile `0x1A`, model `0x44`)

`ryzen_smu` `codename` `23` gerektirir.

- **X3D olmayan modeller (model adı `Ryzen` içerir ve `X3D` içermez) — varsayılan derlemelerde açık yazma yolları:**
  - **Çekirdek başına Curve Optimizer (`cpu.co.coreN`):** işletim sistemi işlemci topolojisi SMU CCD ve çekirdek-devre-dışı sigorta (fuse) haritasıyla eşleştiğinde (herhangi bir etkin CCD'de devre dışı çekirdek yuvası varsa yuva yoklaması da geçtiğinde) ve tüm çekirdekler donanım aralığında (`-50`..=`+50`) okunabildiğinde sunulur. Sigorta haritası okunamıyorsa, tek tam 8 çekirdekli CCD'ye sahip bir işlemcide Curve Optimizer yine sunulur ve işletim sisteminin çekirdek numaraları kullanılır; sigorta haritası okunabilip topolojiyle çelişiyorsa Curve Optimizer kapalı kalır. Ayarlanabilen aralık okunabilen aralıktan dardır: `-40`..=`+10`. Fabrika değeri bu aralığın dışında olan çekirdek sunulmaz.
  - **Boost hız sınırı (`cpu.boost_limit_mhz`):** temiz açılışta okunan fabrika değerinin altına düşürülebilir ve geri çıkarılabilir. Fabrikanın üstüne yalnızca "En yüksek performans" hedefinde, tek seferde `25` MHz'lik bir adımla çıkar (boost sınırı donanım aralığında `2000`..=`6500` MHz okunabildiğinde sunulur; ayarlanabilen en düşük değer `3000` MHz'dir ve fabrika değeri `3000`..=`6500` MHz dışındaysa düğme kapanır).
  - **Güç, akım ve sıcaklık sınırları (`cpu.ppt_w` / PPT, `cpu.tdc_a` / TDC, `cpu.edc_a` / EDC, `cpu.temp_limit_c` / Tctl):** yalnızca düşürme; en çok temiz açılışta okunan fabrika değerine geri çıkarılır. Yalnızca `0x00620105` PM tablosu sürümüyle sunulur; modülün bildiği diğer PM tablosu sürümlerinde kapalı kalır (Curve Optimizer ve boost oralarda yine sunulur). Donanım aralığı dışında okunan bir sınır sunulmaz.
  - SMU bir okumayı işlemezse (isteği değişmeden geri verir, boost sınırını `0` döndürür ya da PM tablosu boş gelir), modül yeniden sorar (bekleme her okuma için ayrı değil, modül kurulurken bir kez harcanır) ve sonra hata yerine "hazır değil" bildirir. İlk CCD'nin ilk çekirdeği için `0` Curve Optimizer değeri yalnızca SMU'nun yanıt verdiği gösterildiği sürece sayılır.
- **Granite Ridge X3D modelleri (model adı `X3D` içerir) ve adında `Ryzen` geçmeyen her model: her derlemede yalnız izleme** (isteğe bağlı elle deneme derlemesi dahil). **Nedeni:** bu parçaların yazma yolu gerçek donanımda ölçülmedi. Orada hiçbir şey sunulmaz ya da yazılmaz (Curve Optimizer, boost, güç ya da sıcaklık sınırı yok); sıcaklık, hız ve güç okunur.
- **Boost, güç, akım ve sıcaklık sınırları için neler ölçüldü** (tek bir Ryzen 7 9700X, PM tablosu sürümü `0x00620105`): 90 °C sıcaklık sınırı, fabrikanın 25 ve 50 MHz üstünde boost sınırları ve 120 W / 80 A / 120 A PPT/TDC/EDC sınırları yazıldı, doğru geri okundu ve eski değerine döndürüldü. Aynı işlemcide yapılan diğer ölçümler (2026-12-22):
    - **Yük altında güç sınırı** (tüm çekirdeklerde hesap yükü, her biri 20 saniye, hesap hatası yok): orada okunan fabrika değerinde, 1000 W'ta, işlemci ortalama 159,2 W çekti ve 95 °C'ye çıktı; 65 W sınırında 65,0 W çekti ve fabrikadaki işin %64'ünü yaptı; 90 W sınırında (bir uykudan sonra ölçüldü) 90,0 W çekti, 64 °C'ye çıktı ve fabrikadaki işin %79'unu yaptı. İş oranı yalnızca o yük için geçerlidir, sizin programlarınız için değil.
    - **Bir uykudan sonra** (48 saniye): bir çekirdekteki `-5` Curve Optimizer değeri ve 90 W güç sınırı, uyanınca yine işlemcideydi. Servis bunları uyanınca yeniden yazar; yazmasaydı yerinde kalıp kalmayacakları ölçülmedi.
    - **Ölçülmeyenler:** akım sınırlarının (TDC, EDC) ve sıcaklık sınırının yük altında tutulduğu; daha yüksek bir boost sınırının daha fazla hız verdiği (5600 MHz sınırında görülen en yüksek hız 5473 MHz idi); boost, akım ve sıcaklık sınırlarının uykudan sonraki hâli; uzun ya da art arda uykular ve başka herhangi bir PM tablosu sürümü.
- **Daha düşük bir sınır nasıl denenir** (donanıma ne zaman yazıldığı, hızının nasıl değerlendirildiği ve kabul edilen yavaşlamayı kimin belirlediği): bkz. [TECHNICAL_DETAILS.tr.md](TECHNICAL_DETAILS.tr.md).
- **Hiç yapılmayanlar (hiçbir hedefte):**
  - Güç ya da akım sınırlarını (`PPT`, `TDC`, `EDC`) temiz açılışta okunan fabrika değerinin üstüne çıkarma
  - Sıcaklık sınırını (`Tctl`) temiz açılışta okunan fabrika değerinin üstüne çıkarma
  - PBO çarpanına (PBO scalar) dokunma (hiç sunulmaz, okunmaz, yazılmaz)

### AMD Ryzen 7000 serisi masaüstü (Zen 4, Raphael — CPUID aile `0x19`, model `0x61`, Raphael X3D dahil)

- **Yalnız izleme** (yalnızca telemetri; hiçbir yazma yolu açık değildir).
- **Nedeni:** SMU yazma komut yolları ve PM tablosu yerleşimleri henüz gerçek donanımda ölçülmedi.

`aituner-ryzen-probe` tanılama aracı SMU'ya komut gönderir ve sigorta yazmaçlarını yalnızca bu modülün tanıdığı ve sürücü kod adı eşleşen bir işlemcide okur; başka bir parçada neden hiçbir şey okumadığını bildirir. Çalıştırmadan önce `aituner-hwd` durdurulmalıdır: sürücünün tek bir ortak argüman tamponu vardır.

## Anakart fanları (`aituner-hw-hwmon-fan`, Linux `hwmon`)

- **Yazılabilir fan eğrileri, yalnızca listedeki işlemcide:** fan eğrisi yalnızca bilgisayarın işlemcisi yukarıdaki listede olduğunda sunulur (kendi ayarı kapalı olan listeli aileler, örneğin Raphael ve X3D modelleri de dahil). İşlemcisi listede olmayan ya da kimliği okunamayan bir bilgisayarda fanlar yalnız izlenir: hiçbir fan düğmesi sunulmaz, fana hiçbir şey yazılmaz; fan hızları ve eğrilerin izlediği algılayıcılar yine okunur. Böyle bir bilgisayarda daha önce saklanmış fan değerleri ne uygulanır ne silinir: sunulmayan değer olarak saklanır ve bildirilir. Eğri sunulan yerde bu yalnızca Nuvoton Smart Fan IV algılayıcı çipleri içindir:
  - `nct6775`, `nct6776`, `nct6779`, `nct6791`, `nct6792`, `nct6793`, `nct6795`, `nct6796`, `nct6797`, `nct6798`, `nct6799`.
  - Bir kanal yalnızca şu koşullarda yazılabilirdir:
    - algılayıcı çip adı sistemde benzersizse (aynı `name` değerini paylaşan çipler, `hwmon` dizin numaraları açılışlar arasında değişebildiği için salt okunur kalır),
    - kanal otomatik çok noktalı eğri kipindeyse (`pwmN_enable = 5`),
    - okunabilir bir sıcaklık kaynağına sahipse (`pwmN_temp_sel`, okunabilir bir `tempM_input` dosyasına işaret ediyorsa),
    - eğride azalmayan sıcaklıklara sahip en az 3 nokta varsa,
    - bir nokta yalnızca sonraki nokta o noktanın tabanına eşit ya da daha yüksek bir hız tutuyorsa sunulur (hızı düşen bir eğri bütünüyle salt okunur olmaz: yalnızca sonraki noktası tabanından düşük hız tutan noktalar dışarıda bırakılır, kanalın algılayıcısı yine izlenir; iki nokta arasında fan oradaki hem tabanın hem fabrika hızının altında dönecekse ve değişiklikten önce orada zaten o kadar yavaş dönmüyorsa değişiklik hiçbir şey yazılmadan reddedilir; yonganın noktalar arasında düz bir çizgi çizdiği kabul edilir (Nuvoton veri sayfaları bu yongaların birkaçı için böyle söylüyor; gerçek bir kartta ölçülmedi)) ve
    - son noktanınki dışındaki tüm eğri noktası PWM dosyaları (`L` noktalı bir eğri için `pwmN_auto_point1_pwm` ile `pwmN_auto_point(L-1)_pwm` arası) sahip tarafından yazılabiliyorsa.
  - **Yazma sınırları ve güvenlik:**
    - Yalnızca son nokta dışındaki her eğri noktasının PWM değeri yazılır. Son eğri noktası, fan denetim kipi, sıcaklık kaynağı, nokta sıcaklıkları ve elle PWM değeri hiçbir zaman değiştirilmez.
    - Sonraki noktanın sıcaklığına göre sıcaklık tabanlı bir en düşük hız tabanı (`floor_pwm`) uygulanır. Noktanın şu anda tuttuğundan yavaş olmayan bir yazma her zaman kabul edilir; böylece sonraki nokta ısınmış olsa bile fabrika değeri geri yazılabilir. Sıfır devir durdurmaya yalnızca modül başlarken `0` tutan ve sonraki noktasının sıcaklığı en çok 45 °C olan eğri noktalarında izin verilir (yeniden başlatmadan önce başka bir programın yazdığı durdurma, fabrika durdurması sayılır). Kayıtlı değerler açılışta, uykudan sonra ve geri almada yazılmadan önce noktalar arasında aynı biçimde denetlenir, ama yalnızca fabrika eğrisiyle karşılaştırılır; koşulu tutmazlarsa bütün fanların yavaşlatılmış noktaları fabrika değerine döner, diğer kayıtlı ayarlar kalır. Kayıtlı bir değerin yazılması, o noktanın kendi tabanı servis başladıktan sonra yükseldiği için reddedilirse bütün ayarlar fabrikaya döner. Sınırlar: fabrika eğrisinin kendisi tabanın altındaysa fanın yalnızca fabrikadan yavaş dönmesi engellenir; ayrıca bir nokta hâlâ kendinden öncekinin altına ayarlanabilir ve fan denetimini yongaya geri veren bazı programlar bunu kabul etmeyebilir.
    - Fabrika değeri tabanın altında olan nokta olduğu gibi bırakılır ve sunulmaz.
    - Ölçülmüş bir aşırı ısınma durumunda fabrikadan yavaş çalışan soğutma düğmeleri saklanan fabrika değerlerine döndürülür (risk onayı olmadan bile). Modelin fabrikadan hızlı yaptığı noktaya dokunulmaz; sıcaklık denetimi onu yine de kapsar.
  - **Henüz gerçek bir çipte denenmedi:** fan yazma yolunun gerçek donanımda uçtan uca bir denemesi yoktur (yazılan eğrinin yeniden başlatmadan sonra kalıp kalmadığı da denetlenmedi). Daha yavaş bir fan parçaların daha sıcak çalışmasına yol açabilir.
  - **Neyin izlendiği:** yazılabilir her eğrinin izlediği sıcaklık algılayıcısı ve işlemci sıcaklığı (eğri yalnızca listedeki bir Ryzen'de sunulur ve işlemci sıcaklığı `ryzen_smu` sürücüsü yokken de `k10temp` üzerinden okunur; okunamazsa bu, okunamayan sıcaklık sayılır), ikisi de 97 °C'ye karşı. Bir anakart algılayıcısını izleyen eğri, işlemci sıcakken bile bu sınırı hiç görmeyebilir.
- **İşlemcisi listede olmayan bir bilgisayarda daha önce yavaşlatılmış fan:** bu programın eski bir sürümü orada bir fanı yavaşlatmışsa, donanım yazılımı eğrisini yeniden yazana kadar yavaş kalabilir. `aituner-hwd` onu ne geri yükler ne izler, çünkü böyle bir bilgisayarda hiçbir şey yazılmaz ve hiçbir algılayıcı sınırı tutulmaz; fabrika ayarına dönüş de yalnız izleme kipi olduğu için reddedilir. Yazılan bir eğrinin yeniden başlatmadan sonra kalıp kalmadığı denetlenmedi.
- **Diğer tüm algılayıcı çipler ve kanallar:** salt okunur (yalnızca fan RPM izlemesi).

## NVIDIA ekran kartları

- **Henüz yok.** Eklendiğinde güvenli çalışma aralıklarını sürücü bildirecektir.

## Listede olmayan donanım

Listede olmayan bir işlemci ya da ekran kartı ne ayarlanır ne okunur. İşlemcisi listede olmayan (ya da tanınamayan) bir bilgisayarda anakart fanları da yalnız izlenir: hiçbir fan eğrisi yazılmaz. Listede olmayan geri kalan her şey yalnız izlenir.
