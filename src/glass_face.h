#pragma once

#include <QImage>
#include <QQuickItem>
#include <QTimer>
#include <QVariant>
#include <QtQml/qqmlregistration.h>

class GlassFace : public QQuickItem {
    Q_OBJECT
    QML_ELEMENT
    Q_PROPERTY(QVariantList points READ points WRITE setPoints NOTIFY pointsChanged)
    Q_PROPERTY(QString material READ material WRITE setMaterial NOTIFY materialChanged)
    Q_PROPERTY(QVariant wallpaper READ wallpaper WRITE setWallpaper NOTIFY wallpaperChanged)
    Q_PROPERTY(QRect wallpaperGeometry READ wallpaperGeometry WRITE setWallpaperGeometry NOTIFY wallpaperGeometryChanged)
    Q_PROPERTY(QPointF screenPosition READ screenPosition WRITE setScreenPosition NOTIFY screenPositionChanged)

public:
    explicit GlassFace(QQuickItem* parent = nullptr);

    QVariantList points() const { return m_points; }
    QString material() const { return m_material; }
    QVariant wallpaper() const { return QVariant::fromValue(m_wallpaper); }
    QRect wallpaperGeometry() const { return m_wallpaperGeometry; }
    QPointF screenPosition() const { return m_screenPosition; }
    void setPoints(const QVariantList& points);
    void setMaterial(const QString& material);
    void setWallpaper(const QVariant& wallpaper);
    void setWallpaperGeometry(const QRect& geometry);
    void setScreenPosition(const QPointF& position);

signals:
    void pointsChanged();
    void materialChanged();
    void wallpaperChanged();
    void wallpaperGeometryChanged();
    void screenPositionChanged();

protected:
    QSGNode* updatePaintNode(QSGNode* oldNode, UpdatePaintNodeData* data) override;
    void geometryChange(const QRectF& newGeometry, const QRectF& oldGeometry) override;

private:
    void paint(QPainter* painter);
    void invalidateCache();

    // The glass is rasterized on the CPU, so it is drawn once and reused. While the
    // item is being resized the last image is stretched, then redrawn once it settles.
    QImage m_cache;
    QTimer m_sizeSettle;
    bool m_cacheStale = true;
    bool m_resizing = false;
    QVariantList m_points;
    QString m_material;
    QImage m_wallpaper;
    QRect m_wallpaperGeometry;
    QPointF m_screenPosition;
    QPointF m_pendingScreenPosition;
    QTimer m_positionSettle;
    bool m_hasScreenPosition = false;
};
