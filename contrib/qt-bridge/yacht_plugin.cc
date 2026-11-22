// Qt generic plugin that syncs the apps QClipboard with yacht, both ways, for
// text and images. Loaded through QT_QPA_GENERIC_PLUGINS (found via
// QT_PLUGIN_PATH), so the app needs no changes. Meant for Qt apps with no
// system clipboard, such as eglfs or linuxfb, including QtWebEngine browsers
//
// Untested. Written without a Qt toolchain
#include <QBuffer>
#include <QByteArray>
#include <QClipboard>
#include <QCoreApplication>
#include <QGenericPlugin>
#include <QGuiApplication>
#include <QImage>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLocalSocket>
#include <QMimeData>
#include <QStandardPaths>
#include <QTimer>
#include <optional>

namespace {

QString sockPath() {
    const QByteArray env = qgetenv("YACHT_SOCK");
    if (!env.isEmpty()) return QString::fromLocal8Bit(env);
    return QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) +
           QStringLiteral("/yacht/yacht.sock");
}

QString ownSource() {
    const QString n = QCoreApplication::applicationName();
    return n.isEmpty() ? QStringLiteral("qt") : n;
}

// Asynchronous so a missing daemon never stalls the UI
void put(const QByteArray &data, const QString &mime, const QString &source) {
    if (data.isEmpty()) return;
    const QByteArray head =
        QJsonDocument(QJsonObject{{"op", "put"},
                                  {"mime", mime},
                                  {"source", source},
                                  {"len", static_cast<qint64>(data.size())}})
            .toJson(QJsonDocument::Compact) +
        '\n';
    auto *s = new QLocalSocket(QCoreApplication::instance());
    QObject::connect(s, &QLocalSocket::connected, s, [s, head, data] {
        s->write(head);
        s->write(data);
    });
    QObject::connect(s, &QLocalSocket::bytesWritten, s, [s] {
        if (s->bytesToWrite() == 0) s->disconnectFromServer();
    });
    QObject::connect(s, &QLocalSocket::disconnected, s, &QObject::deleteLater);
    QObject::connect(s, &QLocalSocket::errorOccurred, s, &QObject::deleteLater);
    s->connectToServer(sockPath());
}

struct Entry {
    QString mime;
    QByteArray data;
};

// Blocking, but only runs after the daemon announces a new entry
std::optional<Entry> fetchById(qint64 id) {
    QLocalSocket s;
    s.connectToServer(sockPath());
    if (!s.waitForConnected(200)) return std::nullopt;
    s.write(QJsonDocument(QJsonObject{{"op", "get"}, {"id", id}}).toJson(QJsonDocument::Compact) + '\n');
    if (!s.waitForBytesWritten(500)) return std::nullopt;
    QByteArray all;
    int nl = -1;
    while ((nl = all.indexOf('\n')) < 0) {
        if (!s.waitForReadyRead(1000)) return std::nullopt;
        all += s.readAll();
    }
    const QJsonObject head = QJsonDocument::fromJson(all.left(nl)).object();
    if (!head.value("ok").toBool()) return std::nullopt;
    const qint64 len = head.value("len").toVariant().toLongLong();
    while (all.size() - nl - 1 < len) {
        if (!s.waitForReadyRead(2000)) return std::nullopt;
        all += s.readAll();
    }
    return Entry{head.value("mime").toString(), all.mid(nl + 1, static_cast<qsizetype>(len))};
}

class Bridge : public QObject {
public:
    explicit Bridge(QObject *parent) : QObject(parent) {
        // Fires on every copy, even with no system clipboard
        connect(QGuiApplication::clipboard(), &QClipboard::dataChanged, this, [this] { onLocalCopy(); });

        // The daemon pushes an event for each new or re-copied entry
        watch_ = new QLocalSocket(this);
        connect(watch_, &QLocalSocket::connected, this, [this] { watch_->write("{\"op\":\"watch\"}\n"); });
        connect(watch_, &QLocalSocket::readyRead, this, [this] { onEvents(); });
        connect(watch_, &QLocalSocket::disconnected, this, [this] { retry(); });
        connect(watch_, &QLocalSocket::errorOccurred, this,
                [this](QLocalSocket::LocalSocketError) { retry(); });
        watch_->connectToServer(sockPath());
    }

private:
    void onLocalCopy() {
        if (applying_) return; // dont echo back what we just set from yacht
        const QMimeData *md = QGuiApplication::clipboard()->mimeData();
        if (!md) return;
        if (md->hasImage()) {
            const QImage img = qvariant_cast<QImage>(md->imageData());
            QByteArray png;
            QBuffer buf(&png);
            buf.open(QIODevice::WriteOnly);
            img.save(&buf, "PNG");
            put(png, QStringLiteral("image/png"), ownSource());
        } else if (md->hasText()) {
            put(md->text().toUtf8(), QStringLiteral("text/plain;charset=utf-8"), ownSource());
        }
    }

    void onEvents() {
        while (watch_->canReadLine()) {
            const QJsonObject o = QJsonDocument::fromJson(watch_->readLine()).object();
            if (o.value("event").toString() != "put") continue; // skips the initial ok reply
            if (o.value("source").toString() == ownSource()) continue; // our own copy
            const QString mime = o.value("mime").toString();
            const bool isText = mime.startsWith("text/");
            if (!isText && !mime.startsWith("image/")) continue;
            const auto e = fetchById(o.value("id").toVariant().toLongLong());
            if (!e) continue;

            auto *md = new QMimeData; // the clipboard takes ownership
            if (isText) {
                const QString t = QString::fromUtf8(e->data);
                if (t.isEmpty()) {
                    delete md;
                    continue;
                }
                md->setText(t);
            } else {
                QImage img;
                if (!img.loadFromData(e->data)) {
                    delete md;
                    continue;
                }
                md->setImageData(img);
            }
            applying_ = true;
            QGuiApplication::clipboard()->setMimeData(md);
            applying_ = false;
        }
    }

    // Reconnects every 3 s while the daemon is unreachable
    void retry() {
        if (retrying_) return;
        retrying_ = true;
        QTimer::singleShot(3000, this, [this] {
            retrying_ = false;
            watch_->abort();
            watch_->connectToServer(sockPath());
        });
    }

    QLocalSocket *watch_ = nullptr;
    bool applying_ = false;
    bool retrying_ = false;
};

} // namespace

class YachtPlugin : public QGenericPlugin {
    Q_OBJECT
    Q_PLUGIN_METADATA(IID QGenericPluginFactoryInterface_iid FILE "yacht.json")
public:
    explicit YachtPlugin(QObject *parent = nullptr) : QGenericPlugin(parent) {}

    QObject *create(const QString &name, const QString &) override {
        if (name.compare(QLatin1String("yacht"), Qt::CaseInsensitive) != 0) return nullptr;
        // The clipboard isnt usable while plugins load, so defer to the event loop
        auto *anchor = new QObject;
        QMetaObject::invokeMethod(anchor, [] { new Bridge(QCoreApplication::instance()); },
                                  Qt::QueuedConnection);
        return anchor;
    }
};

#include "yacht_plugin.moc"
