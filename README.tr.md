# AI Tuner

[English](README.md) | Türkçe

Linux için dil modeli yönetimli, kendi kendine öğrenen işlemci ve ekran kartı undervolt ve hız ayarlayıcısı.

AI Tuner, işlemciniz ve ekran kartınız için kararlı undervolt ve hız ayarlarını elle deneme-yanılma yapmadan bulmayı amaçlar. Siz bir hedef seçeceksiniz, seçtiğiniz dil modeli de sıradaki ayarın hangisi olacağına, ne kadar değişeceğine ve ne zaman durulacağına karar verecek; sistem bu şekilde tasarlanıyor. Ayrı ve yetkili bir servisin her değişikliği kararlılıktan uzaklaşan yönde küçük ve sınırlı adımlarla uygulaması (kararlılığa doğru bir hareket sınırlanmaz), her değeri sabit güvenlik sınırlarına karşı denetlemesi ve kararlılıktan şüphe edildiğinde bilinen son güvenli ayarlara dönmesi planlanıyor.

## Proje durumu

Erken geliştirme aşamasında. Henüz son kullanıcıya hazır bir şey yok.

Bugün var olanlar:

- Donanım tarafı için dokuz Rust paketi (crate): ortak tipler ve mesajlar; plan, karar ve beyin mesajları da burada (`aituner-schema`), donanım modülü sözleşmesi (`aituner-hw-api`), benzetim işlemci ve ekran kartı (`aituner-hw-sim`), AMD Ryzen Zen 4 / Zen 5 SMU modülü (`aituner-hw-ryzen-zen45`), Linux `hwmon` anakart fan eğrisi modülü (`aituner-hw-hwmon-fan`), donanım servisi (`aituner-hwd`; sınır denetimini, aday ve bilinen son güvenli ayarları, çökme ve açılış döngüsü korumasını, sıcaklık ve kalp atışı bekçilerini ve yerel bir denetim soketini içerir), işletim sistemi sözleşmesi (`aituner-platform`) ile Linux uygulaması (`aituner-platform-linux`) ve doğrulamalı işlemci yükleri (`aituner-stress`; beyin de bunu kullanır).
- Donanım servisi kuralları (`aituner-hwd`):
  - `hardware = "auto"` desteklenen sistemlerde gerçek donanımı hedefler (root yetkisi ve `aituner-hwctl accept-risk` ister; henüz paketlenmedi). Ayar dosyası yoksa da varsayılan budur; donanım kökü `/` olur. Hangi düğmelerin açık ya da yalnız izleme kipinde olduğu için bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md).
  - Risk onayı kapısı: `aituner-hwctl accept-risk` ile kullanıcı risk onayı kaydedilmedikçe `aituner-hwd` gerçek donanıma hiçbir şey yazmaz. Risk metni undervolt ve hız aşırtmanın yanında fanları da sayar; eski metne verilmiş onay yeniden istenir. Onaysız olarak yalnızca saklanan fabrika değerlerini yazabilen iki istisna vardır: (1) `aituner-hwctl factory-reset` ve (2) **ölçülmüş** bir aşırı ısınma durumunda fabrikadan yavaş çalışan soğutma düğmelerinin saklanan fabrika değerlerine döndürülmesi (okunamayan sıcaklık bu istisnadan yararlanmaz; modelin fabrikadan hızlı yaptığı bir fan noktasına dokunulmaz; ölçülmüş aşırı ısınmada etkin olan fabrika altı fan değerleri başarısızlık noktası olarak kaydedilir ve modele gönderilir, sonraki bir uyanışta ya da geri almada yeniden yazılmaz). Geçerli onay olmadan yapılan bir açılış hiçbir şey yazmaz; bu yüzden korunan değerlerin çökmesi olarak sayılmaz.
  - Temiz açılış fabrika yakalaması ve durum bağlama: bir açılışta gerçek donanıma ilk kez yazmadan önce `aituner-hwd`, o açılışın donanım değerlerini ve açılış kimliğini `boot.json` (`state_dir` ve `runtime_dir`) olarak kaydeder. `boot.json` bu açılışta yazıldığını gösterirken `factory.json` yoksa, `aituner-hwd` fabrika değerlerini okumayı reddeder, yalnız izleme kipine geçer ve yeniden başlatma ister. Saklanan fabrika değerleri, aday işaretleri ve başarısızlık noktaları `hardware_id` ile bağlanır; donanım değişirse `aituner-hwd` yalnız izleme kipine geçer.
  - Açılış/uyanma yeniden denemeleri ve günlük döndürme: açılışta ya da uykudan uyanınca ayarları yeniden uygulama yalnızca `NotReady` ile başarısız olursa `aituner-hwd`, hemen geri dönmek yerine yapılandırılan `resume_retry_delays_s` takvimiyle (varsayılan `[1, 3, 10]` saniye) yeniden dener. `events.jsonl`, `event_log_max_bytes` sınırını (varsayılan 8 MiB) aştığında `events.jsonl.1` olarak döndürülür. Açılışta düğme değerlerini okurken de "hazır değil" yanıtı veren aygıt beklenir: `start_read_retries` kez (varsayılan 10), aralarında `start_read_pause_ms` milisaniye (varsayılan 500) bırakarak yeniden sorulur. Bu bekleme her düğme için ayrı değil, her açılışta bir kez harcanır: bir düğme bekleyip hakkını bitirdikten sonra ötekilere tek deneme verilir. Hâlâ "hazır değil" yanıtı veren düğme açılışı durdurmaz: o çalışmada sunulmaz (fan düğmeleri ve onların aşırı ısınma bekçisi çalışmaya devam eder; hiç düğme kalmazsa `aituner-hwd` yalnız izleme kipinde çalışır ve denetim soketi açık kalır) ve değeri hiçbir zaman `factory.json` ya da `boot.json` dosyasına yazılmaz. `aituner-hwd` bir çalışmada bir düğmeyi sunmazsa (örneğin sürücü bir açılışta yoksa ya da aygıt meşgul kaldıysa), o düğmenin korunan değeri ayrı saklanır ve `lkg.json` her kaydedilişinde geri yazılır; böylece kaybolmaz. Fabrika ayarına dönüş ya da açılış döngüsü korumasının onaylanması bunları bilerek düşürür; böyle bir düğmeyi dışarıda bırakan fabrika ayarına dönüş bunu söyler ve bilgisayarın yeniden başlatılmasını ister. Hiç düğme kalmadıysa `aituner-hwd` yalnız izleme kipinde olduğu için fabrika ayarına dönüş reddedilir; korunan değer saklı kalır ve sonraki normal açılışta yeniden uygulanır.
  - Sınır kuralları: `never_above_factory` işaretli düğmeler (örneğin işlemci güç, akım ve sıcaklık sınırları) hiçbir hedefte temiz açılışta okunan fabrika değerinin üstüne çıkamaz. Yalnızca `push-limits` altında fabrikanın üstüne çıkabilen düğmeler (boost gibi; fabrikanın üstündeki boost yazma yolu ölçülene kadar varsayılan derlemelerde kapalıdır), korunan değer kararlı sayıldıktan (`LKG_STABLE`, `boot_loop_window_s` süresini sağ atlattıktan) sonra tek seferde en fazla bir adım ilerleyebilir.
- Donanım servisi için Linux platform desteği. Sistemi çoğunlukla yalnızca okur; tek istisnalar geçici bir uyku kilidi ve aşağıda anlatılan isteğe bağlı bekçi anahtarıdır:
  - Başlangıçta önceki açılışın çekirdek günlüğünü işlemci makine kontrolü ve NVIDIA ekran kartı hataları için tarar; her önceki açılışı en fazla bir kez bildirir. Bu olaylar danışma gerektiren olay olarak işaretlenir; bu olaylara beyin tepki verir; ancak yalnızca beynin bu olayları ele alışı benzetimle test edilir, çünkü benzetim çalışması günlük taramasını kapatır (`platform = "none"`) ve bu olaylar orada hiç oluşmaz. Donanım servisinin kendisi bu olaylara tepki vermez.
  - Servis çalıştığı sürece uykuyu kısa süre geciktiren geçici bir uyku kilidi tutar. Bilgisayar uykuya girmeden önce test edilen ayar bilinen son güvenli ayara geri alınır. Bilgisayar uyurken test edilecek yeni bir ayar reddedilir (hedef değişikliği ve fabrika ayarına dönüş reddedilmez); uyanınca ayarlar yeniden yazılıp doğrulanır (yalnız izleme kipinde sadece gözlenir).
  - Varsayılan olarak kapalı bir donanım bekçisi (watchdog) anahtarı. Yalnızca `aituner-hwctl watchdog on` ya da `off` ile istenince değişir ve `/etc` altındaki hiçbir dosyayı düzenlemez, sürücüyü kaldırmaz, bekçinin geri dönüşsüz (nowayout) ayarını değiştirmez. Anahtar açıkken servis her başlangıçta bekçiyi yeniden kurar.
- Beyin: bir kullanıcı servisi (`aituner-brain`; root olarak çalışmayı reddeder). Beş ek paketten oluşur: model sözleşmesi ve ortak HTTP istemcisi (`aituner-ai`), OpenRouter ve Groq için birer ince paket (`aituner-ai-openrouter`, `aituner-ai-groq`), anahtarlık (`aituner-platform-linux-secret`) ve servisin kendisi (`aituner-brain`). Donanıma yalnızca donanım servisinin soketi üzerinden ulaşır; donanım servisi ağ ya da anahtarlık kodu içermez. Bugün yaptıkları:
  - Ayar döngüsü: bir hedef (`cool-quiet`, `cool-performance` ya da `push-limits`) ve bir test kipi (`idle-only` ya da `normal-use`) seçersiniz. Beyin önce bir başlangıç ölçümü alır, modelden bir izleme planı ister, planın her evresini doğrulamalı işlemci yükleriyle sınar ve plan söylediğinde modele yeniden danışır. Bir önceki açılışta çökme olduysa, işlemci makine kontrolü ya da ekran kartı hatası görüldüyse, yük doğrulaması başarısız olduysa, sıcaklık koruması devreye girdiyse ya da hedefi değiştirdiyseniz plan ne derse desin hemen danışır. Hedef ve test kipi her zaman sizin seçtiğiniz olur; bunlarla çelişen bir plan reddedilir. `idle-only` kipinde testler yalnızca masaüstü oturumu boştayken çalışır ve test süresince beyin sistemden uykuya geçmemesini ister. Bu istek donanım servisinin uyku kilidinden ayrıdır ve kapağın kapanmasını ya da zorla askıya almayı engellemez; masaüstünün kendi boşta uykusunu durdurup durdurmadığı ise ölçülmedi.
  - Beyindeki boost ve Curve Optimizer güvenlik kuralları:
    - Boost artışı (`cpu.boost_limit_mhz`; varsayılan derlemelerde kapalı, bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)) yalnızca `push-limits` hedefi ve `idle-only` kipinde, en fazla `25 MHz`'lik adımlarla, korunan değer kararlı sayıldıktan sonra (`LKG_STABLE`; aksi hâlde beyin `lkg_settling` ile bekler) ve tek çekirdek hafif doğrulamalı yükle sınanarak yapılır. Ulaşılan yüzde 95'lik hız artık yükselmediğinde (ya da ölçülemediğinde) artış durur; `push-limits` hedefinden çıkılınca boost fabrika değerine döner.
    - Gerçek donanımda `normal-use` kipinde Curve Optimizer (`cpu.co.coreN`) kararlılıktan uzaklaşamaz; daha ileri yalnızca `idle-only` kipinde doğrulamalı yüklerle gidebilir.
    - Curve Optimizer yeniden sınaması: bir işlemci güç, boost ya da sıcaklık tavanı korunduğunda (elle ya da yanıtı kaybolmuş olarak da), fabrikaya çekildiğinde ya da açılışta aralık dışı bulunduğunda beyin, boştayken doğrulamalı yüklerle (ayarlı her çekirdekte tek çekirdek hafif, ardından tüm çekirdek ağır) korunan Curve Optimizer değerlerini yeniden sınar; hata veren çekirdekleri fabrikaya doğru geri alır ve bu sınama sırasında bilgisayar çökerse fabrika değerinde olmayan tüm CO çekirdeklerini sınamayı yinelemeden bir adım geri alır. Bunu yalnızca planın her evresi bittikten sonra ve yalnızca boşta olma durumunun algılanabildiği yerde yapar; o zamana kadar korunan değerler yeni tavan altında sınanmamış kalır. Sınama model gerektirmez; bu yüzden sağlayıcı anahtarı reddederken de çalışır. Korunan bir çekirdeği adlandıran makine kontrolü kaydedilir ve korunan değer, yalnızca izleme başladığında değil, her evrede bir adım geri alınır.
  - Sağlayıcılar: OpenRouter ve Groq; kendi API anahtarınızla ve ayar dosyasında adını yazdığınız bir modelle. Hangi sağlayıcının kullanılacağını `provider` ayarı belirler (varsayılan `openrouter`; `set-key groq` yapıp `provider = "groq"` yazmazsanız beyin `no_api_key` durumunda kalır). `language` ayarı (varsayılan `tr`, ya da `en`) modelden açıklama alanlarını hangi dilde yazmasının istendiğini belirler. Modele yalnızca özetlenmiş bir görünüm gider: ölçümlerin en küçük, ortalama, en büyük ve yüzde 95'lik değeri, kısa olay özetleri, denenen ayarların geçmişi, ayar tanımları ve çekirdek sayısı. Ham örnekler, bilgisayarın ya da kullanıcının adı, ev dizini, donanım kimliği, çekirdek günlüğünün metni ve API anahtarı hiçbir zaman gönderilmez.
  - Hiçbir şey olmazken modele ne sıklıkla danışılır: model ne zaman yeniden danışılmak istediğini söyler; ancak hiçbir sonuç vermeyen bir danışma (denenecek bir şey yok, bitirilecek bir şey yok, plan değişmedi; tek sonucu modelin yanıtının beynin kendi denetimlerince reddedilmesi olan zamanlanmış bir danışma da sayılır (denetimleri geçip sonra bir denemede donanım servisince reddedilen değer ise bir denemedir ve sayılmaz), böyle bir retten hemen sonraki hızlı tekrarlar ise sayıyı ne artırır ne bitirir) ücretlidir ve modele az şey anlatır; bu yüzden beyin istenenden daha uzun bekleyebilir. Ne kadar uzun bekleyeceğini dakikayla değil, üç hızdan biriyle seçersiniz. `frequent` (sık) modelin istediği sıklıkta danışır, hiçbir sonuç vermeyen danışmalar sürdüğü sürece istenen süre ne kadar kısa olursa olsun 15 dakikadan sık danışmaz (bir deneme, bir ret ya da bir hatadan sonra modele yine daha erken danışılabilir). `gradual` (artarak, varsayılan) başta modelin istediği gibi danışır ve sonuç vermeyen her ardışık danışmadan sonra bekleme süresini ikiye katlar, en çok 4 saate kadar. `rare` (nadiren) en az 2 saat bekler ve sonuç vermeyen her danışmadan sonra daha da uzatır, en çok 6 saate kadar. Bekleme hiçbir zaman modelin istediğinden kısa ve 6 saatten uzun olmaz; başka bir şey olur olmaz (bir deneme, bitirilen bir ayar, başka bir evreye geçiş, değişen bir plan, danışmak için başka bir neden ya da sizin `start` komutunuz) yeniden modelin istediği süreden başlar. Donanım servisinin yazdığı bir olay istenen süreyi yalnızca sürmekte olan bekleme için geri getirir; sayı sürer. Zaten bitmiş bir ayarı yeniden bitirmek ya da yürürlükteki planın aynısını (başka sözlerle de olsa) önermek hiçbir şeyi değiştirmez. Yalnızca ücretli soru bekler: beyin çekirdek günlüğüne ve donanım servisinin olaylarına yine modelin istediği sürede bir bakar, bir hata bulursa eskisi gibi hemen danışır ve `normal-use` kipinde uzayan bekleme sırasında da bilgisayarı gözlemeye devam eder. Modele hiç danışılamıyorken (örneğin anahtar reddedildiyse ya da bağlantı yoksa) bu geçerli değildir: plan bittiyse bu bakışlar en geç `monitor_interval_min` dakikada bir (varsayılan 60) yapılır; bir evre hâlâ açıksa beyin ancak devam edebildiğinde yeniden bakar. Plan bittikten sonra model hiç süre vermemişse bir şey değişmez: yalnızca bir nedenle danışılır. Hız oturumun değil sizin ayarınızdır: beynin veri dizininde saklanır; `start`, `stop`, yeni bir hedef ve yeniden başlatma onu değiştirmez. `aituner-brainctl pace <frequent|gradual|rare>` beyin çalışırken değiştirir; sürmekte olan beklemeye beynin bir sonraki bakışında (modelin istediği süre içinde) uygulanır, çalışan bir denemeyi ya da testi kesmez ve sayacı sıfırlamaz. `status` güncel hızı `consult pace` satırında gösterir. `max_calls_per_day` her hızda geçerlidir.
  - Modelin söylediğinin denetimi: planlar ve kararlar esnek okunur (cevabın içinden JSON ayıklanır, bilinmeyen alanlar yok sayılır), ama her sayı donanım servisinin uyguladığı aynı sabit sınırlara karşı denetlenir. Sınır dışı bir değer kırpılmaz, reddedilir ve nedeni bir sonraki danışmada modele söylenir. Kullanılamayan bir cevap için bir kez daha sorulur; yine olmazsa o tur hiçbir şey değişmez ve ayarlar bilinen son güvenli değerlerde kalır. Üst üste `max_invalid_answers` kadar (varsayılan 3) kullanılamayan cevaptan sonra beyin, siz yeniden `start` diyene kadar bekler. Sağlayıcı anahtarı ya da isteği reddettiğinde (`provider_refused`), model yeterlilik sınavını geçemediğinde (`model_not_qualified`, aşağıya bakın) ve `idle-only` bu sistemde kullanılamadığında (`idle_unsupported`) da aynısı olur.
  - Yeterlilik sınavı: ayarlı modelin donanımı yönetmeye güvenilir olup olmadığını gösteren üç sabit durum. En fazla altı model çağrısı yapar (her durum en çok iki kez sorulur); bunlar da diğer çağrılar gibi günlük sınıra ve bütçeye sayılır. Beyin sınavı kendiliğinden çalıştırır: her sağlayıcı ve model için bir kez, o modele yaptığı ilk çağrıdan (plan ya da danışma) önce; geçmişte o sağlayıcı ve model için geçilmiş bir sınav varsa çalıştırmaz. Geçilen sınav kaydedilir, bu yüzden model yeniden başlatmadan sonra bile bir daha sınanmaz; başka bir sağlayıcı ya da model ilk kullanıldığında sınanır. Sınavı geçemeyen model donanımı yönetmez: beyin ona artık hiçbir şey sormaz, hiçbir ayar uygulamaz ve siz yeniden `start` diyene kadar `status` `waiting for: model_not_qualified` gösterir; `start` sınavı bir kez daha çalıştırır. Beynin yeniden başlaması sınavı yeniden çalıştırmaz; tek istisna şu: kaydedilen oturum `start`'ın verdiği izni saklar, bu yüzden sınavı henüz verilmemiş bir `start`'tan ya da sınavı bir sağlayıcı hatasıyla durmuş bir `start`'tan sonra yeniden başlatma o sınavı verir. Beyin çalışırken, modelin kaldığını gördükten sonra `check-model`'in yazdığı bir sonuç beyni serbest bırakmaz; yalnızca `start` bırakır ve `start` yalnızca gördüğü başarısızlık için bir sınava izin verir. Yeniden başlatmadan sonra geçmiş yeniden okunur; bu yüzden o arada elle yazılmış bir geçti kaydı geçerli sayılır. Sınava yalnızca plan ya da danışma gerektiğinde gelinir: danışma zamanı gelmemiş bir izleme sırasında aşama `monitoring` olarak kalır ve donanım denetimi sürer. Bekleyen bir deneme, model sınavı geçemeyince uygulanmaz, atılır; henüz sınanmamış bir model bekleyen denemeyi durdurmaz. İzleme sırasında böyle beklerken donanım hatası denetimleri ve makine kontrol hatası veren bir çekirdeğin bir adım geri alınması model olmadan sürer. Sınav sırasında sağlayıcının kendisi hata verirse (ulaşılamıyor, anahtar reddedildi, sınır, kullanılamayan cevap, zaman aşımı) sınav o çağrıda durur; bu modelin hükmü sayılmaz: beyin her başarısız çağrıda olduğu gibi bekler (`no_connection`, `provider_refused`, `invalid_answer`) ve "kaldı" kaydı yazmaz. Bugünkü hakkın (`max_calls_per_day`) altı çağrısı kalmadıysa ya da bu ayın bilinen maliyeti `monthly_budget_usd`'ye ulaştıysa beyin bekler (`call_limit`, `budget_exhausted`) ve sınavı başlatmaz. `check-model` aynı sınavı elle çalıştırır ve sonucu aynı biçimde kaydeder; yani elle geçen model ayar başlayınca yeniden sınanmaz, elle kalan model önceki geçişini kaybeder: beyin modele ihtiyaç duyar duymaz siz `start` diyene kadar `model_not_qualified` ile bekler. Bugün altı çağrı hakkı kalmadıysa ya da bütçe bittiyse başlamaz; model sınavı geçemezse ya da sağlayıcı sınav bitmeden hata verirse 1 koduyla çıkar. Beynin okuduğu yapılandırmayı okur, bu yüzden ona da aynı `--config` verilmelidir.
  - Harcama sınırları: `max_calls_per_day` (varsayılan 48) sağlayıcı ücret alsa da almasa da her zaman geçerlidir. `monthly_budget_usd` isteğe bağlıdır ve yalnızca ücreti bilinen çağrıları sayar (OpenRouter ücreti bildirir, Groq bildirmez). Bütçe esnek bir sınırdır: her soru ya da sınavdan önce denetlenir, bu yüzden son soru ya da sınav (bir sınav en fazla altı çağrıdır) ayı sınırın üstüne taşıyabilir. Yalnızca bağlantısı hiç kurulamayan çağrılar günlük sınıra sayılmaz; zaman aşımına uğrayan ya da cevabı yarıda kesilen çağrı sayılır, çünkü sağlayıcı isteği almış ve ücretlendirmiş olabilir. İkisi de geçmiş kaydından UTC gününe ya da ayına göre hesaplanır. Bir sınıra ulaşılınca beyin modele çağrı yapmaz, bekler. `aituner-brainctl status` bu ayın maliyetini, ücreti bilinmeyen çağrı sayısını ve bugün yapılan çağrıları gösterir.
  - API anahtarı: yalnızca sistem anahtarlığında (Secret Service; GNOME Keyring ve KDE'nin KWallet'ı bunu sağlar) durur. Geçmiş veritabanına, bir dosyaya, günlüğe, modele giden isteğe ya da hata iletisine yazılmaz; ekrana basılırken gizlenir. `aituner-brainctl set-key` anahtarı, yazarken ekranda görünmeyecek biçimde sorar. `set-key` ve `check-model` beynin yapılandırmasını okur (`--config`; yoksa, `$XDG_CONFIG_HOME` mutlak bir yola ayarlıysa `$XDG_CONFIG_HOME/aituner/brain.toml`, değilse `~/.config/aituner/brain.toml`; böyle bir dosya yoksa yerleşik varsayılanlar geçerlidir, `platform = "auto"` dahil) ve anahtarlığı açma ya da oluşturma penceresi gösterebilir; benzetim örneğinde anahtarlık kapalı olduğu için `set-key` "secret storage is not available" hatasıyla başarısız olur. Bunu öğrenmeden önce anahtarı sorar; yani hata, anahtar yazıldıktan sonra gelir. Çalışan beyin hiçbir zaman anahtarlık parolası penceresi açmaz; anahtarlık kilitliyse ya da ulaşılamıyorsa bunu söyler ve bekler.
  - Geçmiş: model çağrıları, yeterlilik sınavı sonuçları, planlar, kararlar ve deneme sonuçları, beynin veri dizinindeki bir SQLite dosyasında tutulur. Hedef, kip ve ilerleme kaydedilir; başlatılmış bir oturum beyin yeniden başlatılınca kaldığı yerden sürer. Önceki bir sürümün yaptığı geçmiş dosyası ilk açılışta yerinde yükseltilir; önceki sürüm bundan sonra onu açamaz.
  - Aynı anda tek beyin: veri dizinini kilitler; aynı veri dizinini kullanan ikinci bir beyin başlamayı reddeder. Ayrıca `$XDG_RUNTIME_DIR` içinde, `hwd_socket` yolunun adını taşıyan kullanıcıya özel bir kilit alır; böylece başka bir veri dizini ve sokete sahip olsa bile aynı donanım servisini yönetecek ikinci bir beyin de başlamayı reddeder. `$XDG_RUNTIME_DIR` yoksa yalnızca veri dizini kilitlenir ve beyin başlarken bunu söyler. Kilit kullanıcıya ve `hwd_socket` yoluna göre tutulur: farklı kullanıcıların beyinleri ya da aynı servise farklı yollardan ulaşanlar birbirinden ayırt edilmez; bu yüzden tek beyin çalıştırın.
  - Kapanış: Ctrl+C ya da SIGTERM gelince denemedeki aday ayar geri alınır ve deneme o ana kadar görülen hatalar açısından değerlendirilir (yeniden başlatınca kaldığı yerden sürer), soket dosyası silinir ve süreç 0 koduyla çıkar. İkinci bir sinyal ya da 45 saniye içinde bitirememe, süreci hemen 1 koduyla sonlandırır; bu durumda beynin kalp atışı kesildiği için donanım servisi aday ayarı kendisi geri alır.
  - Masaüstü oturumunun boşta durumundan boşta algılama ve test sırasında sistemden uykuya geçmemesini isteme (kapağın kapanmasını ya da zorla askıya almayı engellemez; masaüstünün kendi boşta uykusuna etkisi ölçülmedi); ikisi de beyin tarafından kullanılır.
- `aituner-brainctl`, beynin komut satırı istemcisi: `status` aşamayı (`stopped`, `baseline`, `planning`, `testing`, `consulting`, `monitoring` ya da `waiting`) ve beklerken nedenini gösterir: `no_api_key`, `keyring_unavailable` (anahtarlık kilitli ya da ulaşılamıyor), `no_model`, `no_connection`, `provider_refused`, `budget_exhausted`, `call_limit`, `not_idle`, `idle_unsupported`, `hwd_unavailable`, `hwd_monitor_only`, `hwd_guard_tripped`, `candidate_active` (donanımda başkasının denediği bir ayar var; ona dokunulmaz), `lkg_settling` (boost adımı, korunan değerin kararlı sayılmasını bekliyor), `invalid_answer`, `model_not_qualified` (model yeterlilik sınavını geçemedi; `start` yeniden dener) ya da `bench_failed`. `status` ayrıca `consult pace` satırını yazar (yukarıya bakın). Diğer komutlar: `start --goal <hedef> --mode <kip>`, `stop`, `pace <frequent|gradual|rare>` (hiçbir sonuç vermeyen danışmalarda modele ne sıklıkla yeniden danışılacağı), `set-key <openrouter|groq>` ve `check-model` (yeterlilik sınavı elle).
- Doğrulamalı işlemci yükleri (`aituner-stress`): hafif, ağır, tüm çekirdek ve dönüşümlü yük/dinlenme desenleri; her biri seçilen işlemci çekirdeklerine sabitlenir. Her turun sonucu önceden hesaplanmış bir referansla karşılaştırılır, yanlış sonuç uyuşmazlık olarak sayılır.
- Varsayılan beş program: donanım servisi `aituner-hwd` ve komut satırı istemcisi `aituner-hwctl`, beyin `aituner-brain` ve istemcisi `aituner-brainctl`, bir de yük aracı `aituner-stress`. Ayrıca `--features probe` ile iki isteğe bağlı salt okunur ölçüm aracı (`aituner-hw-ryzen-zen45` içinde `aituner-ryzen-probe`, `aituner-hw-hwmon-fan` içinde `aituner-fan-probe`) derlenebilir. `aituner-ryzen-probe` çalıştırılmadan önce `aituner-hwd` durdurulmalıdır: SMU sürücüsünün tek bir ortak argüman tamponu vardır. `hardware = "auto"` ile `aituner-hwd` desteklenen sistemlerde gerçek donanımı hedefler; benzetim örneği `[hardware.sim]` kullanır.
- Henüz gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı (gerçek donanımda ayarlamayı denenmiş, kararlı ya da güvenli saymayın). Henüz yapılmayanlar: NVIDIA donanım modülü, ölçülmemiş Ryzen yazma yolları (bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)), beyin ya da donanım servisi için systemd birimi, kurulum aracı ve panel. Beyin, OpenRouter ile donanım benzetimi karşısında denenmiştir; otomatik testler yine yerel bir sahte sunucu kullanır ve gerçek bir sağlayıcıyı ya da gerçek anahtarlığı çağırmaz.

## Güvenlik uyarısı

Undervolt yapmak, hız ya da güç sınırlarını ve fan eğrilerini değiştirmek sistemi kararsız ya da daha sıcak hâle getirebilir: uygulamalar kapanabilir, sistem donabilir ya da yeniden başlayabilir, kaydedilmemiş işler kaybolabilir. Fan eğrileri yalnızca bilgisayarın işlemcisi desteklenen listede olduğunda sunulur; başka bir işlemcide ya da kimliği okunamayan bir işlemcide fanlar yalnız izlenir ve onlara hiçbir şey yazılmaz. Fan yazma yolu henüz gerçek bir çipte denenmedi ve daha yavaş bir fan parçaların daha sıcak çalışmasına yol açabilir; yalnızca yazılabilir her eğrinin izlediği sıcaklık algılayıcısı ve işlemci sıcaklığı 97 °C'ye karşı izlenir; bir anakart algılayıcısını izleyen eğri, işlemci sıcakken bile bu sınırı hiç görmeyebilir. Bu yazılım hiçbir garanti vermez (bkz. [Lisans](#lisans)). Kullanım sorumluluğu size aittir.

AMD, Curve Optimizer dahil Precision Boost Overdrive ayarlarını hız aşırtma (overclock) sayar; bu, işlemcinizin garantisini etkileyebilir. Kullanmadan önce donanım üreticinizin garanti koşullarına bakın.

Linux'ta Ryzen ayarları donanım yazılımına (firmware) kaydedilmez; bilgisayar yeniden başlatılınca sıfırlanır. `hwmon` üzerinden yazılan anakart fan eğrilerinin yeniden başlatmadan sonra kalıp kalmadığı doğrulanmadı.

Güvenlik katmanları. Donanım servisinde uygulandılar ve benzetim ile sahte donanım ağaçları üzerinde test edildiler; henüz gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı:

- Donanım servisinin uyguladığı, dil modelinin aşamayacağı kesin sınırlar.
- Bir ayarın kararlılıktan uzaklaşan yönde tek adımda ne kadar değişebileceğine üst sınır (kararlılığa doğru hareket sınırlanmaz).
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

- **Üç hedef:** *Serin ve sessiz*, *Serin ama performanslı*, *Sınırları zorla*. — Beyin bunları kabul eder ve benzetimle çalışır; Ryzen ve Nuvoton fanları için gerçek donanım modülleri vardır, ancak henüz gerçek donanımda uçtan uca deneme yapılmadı
- **Resmî olarak izin verilen her ayar:** yapay zekânın, üreticinin resmî olarak izin verdiği her ayarla çalışması amaçlanır: güç sınırları, hız sınırları, voltaj/frekans eğrisi kaydırmaları ve fan denetimi. Güç, akım ve sıcaklık sınırları hiçbir hedefte fabrikanın üstüne çıkmaz. Boost yalnızca *Sınırları zorla* altında fabrikanın üstüne çıkabilir ve bu, ölçülene kadar kapalıdır. Fanlar her hedefte fabrikadan hızlı çalışabilir, Curve Optimizer kararlılık için biraz yükseltilebilir. — `aituner-hwd` ve desteklenen Ryzen/fan modüllerinde uygulandı (bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)); NVIDIA ve ölçülmemiş Ryzen sınırları kapalı ya da planlandı
- **İki test zamanı:** normal kullanım sırasında ya da yalnızca bilgisayar boştayken. — Beyin ikisini de benzetimle destekler; gerçek donanım modülleri vardır, ancak henüz gerçek donanımda uçtan uca deneme yapılmadı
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

Benzetim örneği (`examples/hwd-sim.toml`) ayarları yalnızca benzetime yazar. Desteklenen sistemlerde `hardware = "auto"` gerçek donanımı hedefler; root yetkisi ve `aituner-hwctl accept-risk` ile açık kullanıcı risk onayı gerektirir (henüz paketlenmedi ve gerçek donanımda normal derlemeyle uçtan uca bir ayar denemesi yapılmadı — bkz. [SUPPORTED_HARDWARE.tr.md](SUPPORTED_HARDWARE.tr.md)). `platform = "auto"` ile donanım servisinin gerçek sistemde yaptığı diğer değişiklikler: çalışırken tuttuğu geçici uyku kilidi ve isteğe bağlı bekçi anahtarını açtıysanız bekçiyi kurmaktır (anahtarı çevirdiğinizde ve her servis başlangıcında). Anahtarı kapatmak systemd'nin çalışma zamanı bekçisini 0'a çeker; systemd'de kendiniz kurduğunuz bir çalışma zamanı bekçisi varsa o da durur. Bekçi "durdurulamaz" ayarıyla çalışıyorsa hiçbir şey değiştirilmez, bunun yerine yeniden başlatma gerekir. `platform = "auto"` ile beyin ayrıca `idle-only` testleri sırasında sistemden uykuya geçmemesini ister, `aituner-brainctl set-key` gerçek anahtarlığa yazar (anahtarlığı açma ya da oluşturma penceresi çıkabilir) ve beynin testleri gerçek işlemci yükü bindirir; bunların hiçbiri ayar yazmaz.

## Yol haritası

| Aşama | Durum |
|---|---|
| Temel ve donanım servisi | Sürüyor |
| Linux platform desteği ve yük testleri | Tamamlandı |
| Yapay zekâ katmanı ve beyin | Yazıldı ve benzetimle test edildi; OpenRouter ile benzetim üzerinde denendi |
| Ryzen modülü | Granite Ridge CO ve aşağı boost ile Raphael izleme için uygulandı; henüz gerçek donanımda uçtan uca deneme yok |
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
