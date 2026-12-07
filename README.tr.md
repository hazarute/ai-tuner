# AI Tuner

[English](README.md) | Türkçe

Linux için dil modeli yönetimli, kendi kendine öğrenen işlemci ve ekran kartı undervolt ve hız ayarlayıcısı.

AI Tuner, işlemciniz ve ekran kartınız için kararlı undervolt ve hız ayarlarını elle deneme-yanılma yapmadan bulmayı amaçlar. Siz bir hedef seçeceksiniz, seçtiğiniz dil modeli de sıradaki ayarın hangisi olacağına, ne kadar değişeceğine ve ne zaman durulacağına karar verecek; sistem bu şekilde tasarlanıyor. Ayrı ve yetkili bir servisin her değişikliği küçük ve sınırlı adımlarla uygulaması, her değeri sabit güvenlik sınırlarına karşı denetlemesi ve kararlılıktan şüphe edildiğinde bilinen son güvenli ayarlara dönmesi planlanıyor.

## Proje durumu

Erken geliştirme aşamasında. Henüz son kullanıcıya hazır bir şey yok.

Bugün var olanlar:

- Dört Rust kütüphane paketi (crate): ortak tipler ve mesajlar (`aituner-schema`), donanım modülü sözleşmesi (`aituner-hw-api`), benzetim işlemci ve ekran kartı (`aituner-hw-sim`) ve donanım servisinin ilk parçası (`aituner-hwd`); bu parça şu an yalnızca sınır denetimi mantığını içerir.
- Henüz çalıştırılabilir bir program yok.
- Hiçbir şey gerçek donanıma dokunmaz. Her şey benzetim üzerinde çalışır.

## Güvenlik uyarısı

Undervolt yapmak ve hız ya da güç sınırlarını değiştirmek sistemi kararsız hâle getirebilir: uygulamalar kapanabilir, sistem donabilir ya da yeniden başlayabilir, kaydedilmemiş işler kaybolabilir. Bu yazılım hiçbir garanti vermez (bkz. [Lisans](#lisans)). Kullanım sorumluluğu size aittir.

Linux'ta bu ayarlar donanım yazılımına (firmware) kaydedilmez; bilgisayar yeniden başlatılınca sıfırlanır.

Planlanan güvenlik katmanları:

- Donanım servisinin uyguladığı, dil modelinin aşamayacağı kesin sınırlar.
- Bir ayarın tek adımda ne kadar değişebileceğine üst sınır.
- Her yazılan değerin geri okunarak doğrulanması.
- Bir eşik aşıldığında test edilen ayarı geri alan sıcaklık bekçisi.
- Açılışta çökme algılama: çökme sırasında test edilmekte olan ayar başarısız sayılır ve bilinen son güvenli ayarlar geri yüklenir.
- Tek tıkla fabrika ayarlarına dönüş.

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

Gereksinim: 2024 sürümünü (edition) destekleyen bir Rust araç zinciri (Rust 1.85 ya da daha yenisi).

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

Derleme şu an yalnızca kütüphane üretir.

## Kullanım

Henüz son kullanıcıya yönelik bir kullanım yok. Benzetim donanımıyla çalıştırma talimatları, çalıştırılabilir bir program olduğunda eklenecek.

## Yol haritası

| Aşama | Durum |
|---|---|
| Temel ve donanım servisi | Sürüyor |
| Linux platform desteği ve yük testleri | Planlandı |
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
