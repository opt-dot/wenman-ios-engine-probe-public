import CoreImage
import SwiftUI
import UIKit

private enum FilmstripMetrics {
    static func cellSize(for axis: ReaderFilmAxis) -> CGSize {
        axis == .bottom
            ? CGSize(width: 62.4, height: 81.6)
            : CGSize(width: 52.8, height: 72)
    }

    static func spacing(for axis: ReaderFilmAxis, dense: Bool) -> CGFloat {
        switch axis {
        case .bottom:
            return dense ? -38.4 : 7.2
        case .side:
            return dense ? -48 : 7.2
        }
    }

    static func step(for axis: ReaderFilmAxis, dense: Bool) -> CGFloat {
        let size = cellSize(for: axis)
        let extent = axis == .bottom ? size.width : size.height
        return extent + spacing(for: axis, dense: dense)
    }

    static let cornerRadius: CGFloat = 7.2
    static let activeBorderColor = UIColor(
        red: 55.0 / 255.0,
        green: 224.0 / 255.0,
        blue: 122.0 / 255.0,
        alpha: 1
    )
}

/// 边缘渐进模糊用的两档预模糊缩略图：2.5pt 和贴边最大 5pt。
/// 滚动时只改这两个图层的 alpha，不再每帧现算模糊，避免重新掉回低帧率。
private final class MangaThumbnailBlurPack {
    let soft: UIImage
    let strong: UIImage

    init(soft: UIImage, strong: UIImage) {
        self.soft = soft
        self.strong = strong
    }
}

private final class MangaThumbnailBlurStore {
    static let shared = MangaThumbnailBlurStore()

    private let cache = NSCache<NSString, MangaThumbnailBlurPack>()
    private let queue = DispatchQueue(label: "com.wenman.filmstrip.blur", qos: .utility)
    private let context = CIContext()

    private init() {
        cache.countLimit = 64
        cache.totalCostLimit = 32 * 1024 * 1024
    }

    private func cacheKey(
        unit: ReaderUnit,
        page: Int,
        axis: ReaderFilmAxis,
        scale: CGFloat
    ) -> NSString {
        let axisKey = axis == .bottom ? "b" : "s"
        let scaleKey = Int((scale * 100).rounded())
        return "\(unit.id)|\(page)|\(axisKey)|\(scaleKey)" as NSString
    }

    func cachedPack(
        unit: ReaderUnit,
        page: Int,
        axis: ReaderFilmAxis,
        scale: CGFloat
    ) -> MangaThumbnailBlurPack? {
        cache.object(forKey: cacheKey(unit: unit, page: page, axis: axis, scale: scale))
    }

    func loadPack(
        unit: ReaderUnit,
        page: Int,
        axis: ReaderFilmAxis,
        image: UIImage,
        scale: CGFloat
    ) async -> MangaThumbnailBlurPack? {
        let key = cacheKey(unit: unit, page: page, axis: axis, scale: scale)
        if let cached = cache.object(forKey: key) {
            return cached
        }
        return await withCheckedContinuation { continuation in
            queue.async {
                if let cached = self.cache.object(forKey: key) {
                    continuation.resume(returning: cached)
                    return
                }
                let pack = Self.makePack(
                    image: image,
                    axis: axis,
                    scale: scale,
                    context: self.context
                )
                if let pack {
                    let softBytes = (pack.soft.cgImage?.bytesPerRow ?? 0)
                        * (pack.soft.cgImage?.height ?? 0)
                    let strongBytes = (pack.strong.cgImage?.bytesPerRow ?? 0)
                        * (pack.strong.cgImage?.height ?? 0)
                    self.cache.setObject(
                        pack,
                        forKey: key,
                        cost: softBytes + strongBytes
                    )
                }
                continuation.resume(returning: pack)
            }
        }
    }

    private static func makePack(
        image: UIImage,
        axis: ReaderFilmAxis,
        scale: CGFloat,
        context: CIContext
    ) -> MangaThumbnailBlurPack? {
        let size = FilmstripMetrics.cellSize(for: axis)
        let format = UIGraphicsImageRendererFormat()
        format.scale = scale
        format.opaque = true
        let renderer = UIGraphicsImageRenderer(size: size, format: format)
        let base = renderer.image { context in
            UIColor.black.setFill()
            context.fill(CGRect(origin: .zero, size: size))
            let targetAspect = size.width / max(size.height, 1)
            let sourceAspect = image.size.width / max(image.size.height, 1)
            var drawRect = CGRect(origin: .zero, size: size)
            if sourceAspect > targetAspect {
                let width = size.height * sourceAspect
                drawRect = CGRect(
                    x: (size.width - width) / 2,
                    y: 0,
                    width: width,
                    height: size.height
                )
            } else {
                let height = size.width / max(sourceAspect, 0.001)
                drawRect = CGRect(
                    x: 0,
                    y: (size.height - height) / 2,
                    width: size.width,
                    height: height
                )
            }
            image.draw(in: drawRect)
        }
        guard let cgImage = base.cgImage else { return nil }
        let source = CIImage(cgImage: cgImage)
        let extent = source.extent

        func blurred(radiusInPoints: CGFloat) -> UIImage? {
            guard let filter = CIFilter(name: "CIGaussianBlur") else { return nil }
            filter.setValue(source.clampedToExtent(), forKey: kCIInputImageKey)
            filter.setValue(radiusInPoints * scale, forKey: kCIInputRadiusKey)
            guard let output = filter.outputImage?.cropped(to: extent),
                let outputCG = context.createCGImage(output, from: extent)
            else { return nil }
            return UIImage(cgImage: outputCG)
        }

        guard let soft = blurred(radiusInPoints: 2.5),
            let strong = blurred(radiusInPoints: 5)
        else {
            return nil
        }
        return MangaThumbnailBlurPack(soft: soft, strong: strong)
    }
}

struct MangaFilmstripView: View {
    let unit: ReaderUnit
    let pageCount: Int
    let currentPage: Int
    let axis: ReaderFilmAxis
    @Binding var dense: Bool
    let enabled: Bool
    let onSelect: (Int) -> Void

    @State private var pinchHandled = false

    var body: some View {
        MangaFilmstripRepresentable(
            unit: unit,
            pageCount: pageCount,
            currentPage: currentPage,
            axis: axis,
            dense: dense,
            enabled: enabled,
            onSelect: onSelect
        )
        .simultaneousGesture(
            MagnificationGesture()
                .onChanged { value in
                    guard !pinchHandled else { return }
                    if value < 0.9 {
                        pinchHandled = true
                        dense = true
                    } else if value > 1.1 {
                        pinchHandled = true
                        dense = false
                    }
                }
                .onEnded { _ in
                    pinchHandled = false
                }
        )
    }
}

private struct MangaFilmstripRepresentable: UIViewRepresentable {
    let unit: ReaderUnit
    let pageCount: Int
    let currentPage: Int
    let axis: ReaderFilmAxis
    let dense: Bool
    let enabled: Bool
    let onSelect: (Int) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    func makeUIView(context: Context) -> MangaFilmstripContainerView {
        let view = MangaFilmstripContainerView()
        context.coordinator.attach(to: view)
        return view
    }

    func updateUIView(_ uiView: MangaFilmstripContainerView, context: Context) {
        context.coordinator.update(
            unit: unit,
            pageCount: pageCount,
            currentPage: currentPage,
            axis: axis,
            dense: dense,
            enabled: enabled,
            onSelect: onSelect
        )
    }

    static func dismantleUIView(_ uiView: MangaFilmstripContainerView, coordinator: Coordinator) {
        coordinator.tearDown()
    }

    @MainActor
    final class Coordinator: NSObject, UICollectionViewDataSource, UICollectionViewDelegate {
        private weak var container: MangaFilmstripContainerView?
        private var unit: ReaderUnit?
        private var pageCount = 0
        private var axis: ReaderFilmAxis = .bottom
        private var dense = false
        private var enabled = false
        private var currentPage = 0
        private var lastParentPage: Int?
        private var highlightedPage = 0
        private var isProgrammaticScroll = false
        private var isUserSnap = false
        private var hasCentered = false
        private var canLoadThumbnails = false
        private let maxBackwardThumbnailPages = 5
        private var onSelect: ((Int) -> Void)?

        private var collectionView: UICollectionView? { container?.collectionView }
        private var layout: MangaFilmstripLayout? { collectionView?.collectionViewLayout as? MangaFilmstripLayout }

        func attach(to view: MangaFilmstripContainerView) {
            container = view
            view.collectionView.dataSource = self
            view.collectionView.delegate = self
            view.collectionView.register(
                MangaFilmstripCell.self,
                forCellWithReuseIdentifier: MangaFilmstripCell.reuseIdentifier
            )
            view.onBoundsSizeChange = { [weak self] in
                self?.handleBoundsChange()
            }
        }

        func tearDown() {
            collectionView?.dataSource = nil
            collectionView?.delegate = nil
            container?.onBoundsSizeChange = nil
            container = nil
        }

        func update(
            unit: ReaderUnit,
            pageCount: Int,
            currentPage: Int,
            axis: ReaderFilmAxis,
            dense: Bool,
            enabled: Bool,
            onSelect: @escaping (Int) -> Void
        ) {
            guard let container, let cv = collectionView, let layout else { return }

            let oldUnit = self.unit
            let oldCount = self.pageCount
            let oldAxis = self.axis
            let oldDense = self.dense
            let oldEnabled = self.enabled
            let newCount = max(1, pageCount)
            let clampedPage = min(max(currentPage, 0), newCount - 1)

            self.unit = unit
            self.pageCount = newCount
            self.currentPage = currentPage
            self.axis = axis
            self.dense = dense
            self.enabled = enabled
            self.onSelect = onSelect

            layout.axis = axis
            layout.dense = dense
            container.setAxis(axis)

            let contentChanged = oldUnit != unit || oldCount != newCount
            let layoutChanged = oldAxis != axis || oldDense != dense

            if contentChanged {
                canLoadThumbnails = false
                layout.invalidateLayout()
                cv.reloadData()
                lastParentPage = clampedPage
                highlightedPage = clampedPage
                isProgrammaticScroll = false
                isUserSnap = false
                hasCentered = false
                if cv.bounds.width > 1, cv.bounds.height > 1 {
                    centerAndEnableThumbnails(on: clampedPage)
                }
            } else if layoutChanged {
                canLoadThumbnails = false
                layout.invalidateLayout()
                lastParentPage = clampedPage
                highlightedPage = clampedPage
                isProgrammaticScroll = false
                isUserSnap = false
                hasCentered = false
                if cv.bounds.width > 1, cv.bounds.height > 1 {
                    centerAndEnableThumbnails(on: clampedPage)
                }
            } else {
                if oldEnabled != enabled {
                    reloadVisibleCells()
                }
                if lastParentPage == nil {
                    lastParentPage = clampedPage
                    highlightedPage = clampedPage
                    if cv.bounds.width > 1, cv.bounds.height > 1 {
                        centerAndEnableThumbnails(on: clampedPage)
                    }
                } else if clampedPage != lastParentPage {
                    lastParentPage = clampedPage
                    highlightedPage = clampedPage
                    updateActiveCells(animated: true)
                    refreshVisibleThumbnailLoading()
                    scrollToPageAnimated(clampedPage)
                }
            }

            if !hasCentered, cv.bounds.width > 1, cv.bounds.height > 1 {
                centerAndEnableThumbnails(on: highlightedPage)
            }
            updateEdgeBlur()
        }

        private func handleBoundsChange() {
            guard let cv = collectionView, cv.bounds.width > 1, cv.bounds.height > 1 else { return }
            guard !hasCentered else { return }
            centerAndEnableThumbnails(on: highlightedPage)
        }

        private func centerAndEnableThumbnails(on page: Int) {
            guard let cv = collectionView, pageCount > 0,
                cv.bounds.width > 1, cv.bounds.height > 1
            else { return }
            cv.layoutIfNeeded()
            centerOnPage(page)
            cv.layoutIfNeeded()
            canLoadThumbnails = true
            reloadVisibleCells()
            updateActiveCells(animated: false)
        }

        private func centerOnPage(_ page: Int) {
            guard let cv = collectionView, pageCount > 0 else { return }
            isProgrammaticScroll = false
            isUserSnap = false
            cv.setContentOffset(centeredOffset(for: page), animated: false)
            hasCentered = true
        }

        private func scrollToPageAnimated(_ page: Int) {
            guard let cv = collectionView, pageCount > 0,
                cv.bounds.width > 1, cv.bounds.height > 1
            else { return }
            cv.layoutIfNeeded()
            let target = centeredOffset(for: page)
            let current = cv.contentOffset
            let distance = abs(
                axis == .bottom ? target.x - current.x : target.y - current.y
            )
            guard distance > 0.5 else { return }
            isProgrammaticScroll = true
            isUserSnap = false
            cv.setContentOffset(target, animated: true)
        }

        private func centeredOffset(for page: Int) -> CGPoint {
            guard let layout else { return .zero }
            let clamped = min(max(page, 0), max(pageCount - 1, 0))
            let value = CGFloat(clamped) * layout.step
            return axis == .bottom
                ? CGPoint(x: value, y: 0)
                : CGPoint(x: 0, y: value)
        }

        private func nearestPage(for offset: CGFloat) -> Int {
            guard let layout, pageCount > 0, layout.step > 0 else { return 0 }
            let page = Int((offset / layout.step).rounded())
            return min(max(page, 0), pageCount - 1)
        }

        private func updateActiveCells(animated: Bool) {
            guard let cv = collectionView else { return }
            for indexPath in cv.indexPathsForVisibleItems {
                guard let cell = cv.cellForItem(at: indexPath) as? MangaFilmstripCell else { continue }
                cell.setActive(
                    indexPath.item == highlightedPage,
                    dense: dense,
                    axis: axis,
                    animated: animated
                )
            }
        }

        /// 与 Android 一致：离两侧边界越近，边缘模糊越深。
        /// 用每格实际露出来的那一小条计算，密叠时不会几格都顶到最大模糊。
        private func edgeBlurStrength(for page: Int) -> CGFloat {
            guard let cv = collectionView, let layout else { return 0 }
            let horizontal = axis == .bottom
            let viewSpan = horizontal ? cv.bounds.width : cv.bounds.height
            guard viewSpan > 1, layout.step > 0 else { return 0 }
            let cellSpan = horizontal
                ? FilmstripMetrics.cellSize(for: axis).width
                : FilmstripMetrics.cellSize(for: axis).height
            let bandRatio: CGFloat = dense ? 0.42 : 0.24
            let zone = max(24, min(2.5 * layout.step, viewSpan * bandRatio))
            let offset = horizontal ? cv.contentOffset.x : cv.contentOffset.y
            let center = viewSpan / 2 + CGFloat(page) * layout.step - offset
            let sliver = max(8, min(cellSpan, layout.step))
            let visibleCenter = center - cellSpan / 2 + sliver / 2
            let distance = max(0, min(visibleCenter, viewSpan - visibleCenter))
            guard distance < zone else { return 0 }
            let strength = 1 - distance / zone
            return strength > 0.02 ? strength : 0
        }

        private func updateEdgeBlur() {
            guard let cv = collectionView else { return }
            for indexPath in cv.indexPathsForVisibleItems {
                guard let cell = cv.cellForItem(at: indexPath) as? MangaFilmstripCell else { continue }
                cell.setEdgeBlur(edgeBlurStrength(for: indexPath.item))
            }
        }

        private func reloadVisibleCells() {
            guard let cv = collectionView else { return }
            let paths = cv.indexPathsForVisibleItems
            guard !paths.isEmpty else { return }
            UIView.performWithoutAnimation {
                cv.reloadItems(at: paths)
            }
        }

        private func shouldLoadThumbnail(for page: Int) -> Bool {
            guard enabled, canLoadThumbnails, pageCount > 0 else { return false }
            return page >= max(0, highlightedPage - maxBackwardThumbnailPages)
        }

        private func refreshVisibleThumbnailLoading() {
            guard let cv = collectionView else { return }
            for indexPath in cv.indexPathsForVisibleItems {
                guard let cell = cv.cellForItem(at: indexPath) as? MangaFilmstripCell else { continue }
                cell.setLoadingEnabled(shouldLoadThumbnail(for: indexPath.item))
            }
        }

        private func finishUserScroll() {
            guard let cv = collectionView, pageCount > 0,
                !isProgrammaticScroll, !isUserSnap
            else { return }
            let position = axis == .bottom ? cv.contentOffset.x : cv.contentOffset.y
            let page = nearestPage(for: position)
            highlightedPage = page
            updateActiveCells(animated: true)
            refreshVisibleThumbnailLoading()

            let target = centeredOffset(for: page)
            let current = cv.contentOffset
            let distance = abs(
                axis == .bottom ? target.x - current.x : target.y - current.y
            )
            if distance > 0.5 {
                isUserSnap = true
                cv.setContentOffset(target, animated: true)
                return
            }
            if lastParentPage != page {
                lastParentPage = page
                onSelect?(page)
            }
        }

        // MARK: UICollectionViewDataSource

        func collectionView(_ collectionView: UICollectionView, numberOfItemsInSection section: Int) -> Int {
            pageCount
        }

        func collectionView(
            _ collectionView: UICollectionView,
            cellForItemAt indexPath: IndexPath
        ) -> UICollectionViewCell {
            guard let cell = collectionView.dequeueReusableCell(
                withReuseIdentifier: MangaFilmstripCell.reuseIdentifier,
                for: indexPath
            ) as? MangaFilmstripCell else {
                return UICollectionViewCell()
            }
            if let unit {
                cell.configure(
                    unit: unit,
                    page: indexPath.item,
                    enabled: shouldLoadThumbnail(for: indexPath.item),
                    active: indexPath.item == highlightedPage,
                    dense: dense,
                    axis: axis
                )
            }
            cell.setEdgeBlur(edgeBlurStrength(for: indexPath.item))
            return cell
        }

        func collectionView(
            _ collectionView: UICollectionView,
            didEndDisplaying cell: UICollectionViewCell,
            forItemAt indexPath: IndexPath
        ) {
            (cell as? MangaFilmstripCell)?.cancelLoading()
        }

        func collectionView(_ collectionView: UICollectionView, didSelectItemAt indexPath: IndexPath) {
            let page = min(max(indexPath.item, 0), max(pageCount - 1, 0))
            collectionView.deselectItem(at: indexPath, animated: false)
            highlightedPage = page
            updateActiveCells(animated: true)
            refreshVisibleThumbnailLoading()
            let parentChanged = lastParentPage != page
            lastParentPage = page
            if parentChanged {
                onSelect?(page)
            }
            scrollToPageAnimated(page)
        }

        // MARK: UIScrollViewDelegate

        func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
            isProgrammaticScroll = false
            isUserSnap = false
        }

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            updateEdgeBlur()
            guard pageCount > 0, !isProgrammaticScroll, !isUserSnap else { return }
            let position = axis == .bottom ? scrollView.contentOffset.x : scrollView.contentOffset.y
            let page = nearestPage(for: position)
            if page != highlightedPage {
                highlightedPage = page
                updateActiveCells(animated: true)
                refreshVisibleThumbnailLoading()
            }
        }

        func scrollViewWillEndDragging(
            _ scrollView: UIScrollView,
            withVelocity velocity: CGPoint,
            targetContentOffset: UnsafeMutablePointer<CGPoint>
        ) {
            guard let layout, pageCount > 0, !isProgrammaticScroll, !isUserSnap else { return }
            let proposed = axis == .bottom
                ? targetContentOffset.pointee.x
                : targetContentOffset.pointee.y
            let page = nearestPage(for: proposed)
            let snapped = centeredOffset(for: page)
            targetContentOffset.pointee = snapped
        }

        func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
            guard !decelerate else { return }
            finishUserScroll()
        }

        func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
            finishUserScroll()
        }

        func scrollViewDidEndScrollingAnimation(_ scrollView: UIScrollView) {
            if isProgrammaticScroll {
                isProgrammaticScroll = false
                return
            }
            if isUserSnap {
                isUserSnap = false
                finishUserScroll()
            }
        }
    }
}

@MainActor
private final class MangaFilmstripContainerView: UIView {
    let layout: MangaFilmstripLayout
    let collectionView: UICollectionView
    private let maskLayer = CAGradientLayer()
    private var currentAxis: ReaderFilmAxis = .bottom
    private var lastBoundsSize: CGSize = .zero
    var onBoundsSizeChange: (() -> Void)?

    override init(frame: CGRect) {
        let layout = MangaFilmstripLayout()
        self.layout = layout
        collectionView = UICollectionView(frame: .zero, collectionViewLayout: layout)
        super.init(frame: frame)
        backgroundColor = .clear
        isOpaque = false

        collectionView.backgroundColor = .clear
        collectionView.isOpaque = false
        collectionView.clipsToBounds = true
        collectionView.contentInsetAdjustmentBehavior = .never
        collectionView.showsHorizontalScrollIndicator = false
        collectionView.showsVerticalScrollIndicator = false
        collectionView.decelerationRate = .normal
        collectionView.alwaysBounceHorizontal = true
        collectionView.alwaysBounceVertical = false

        maskLayer.colors = [
            UIColor.clear.cgColor,
            UIColor.black.cgColor,
            UIColor.black.cgColor,
            UIColor.clear.cgColor,
        ]
        maskLayer.locations = [0, 0.2, 0.8, 1]
        maskLayer.startPoint = CGPoint(x: 0, y: 0.5)
        maskLayer.endPoint = CGPoint(x: 1, y: 0.5)

        addSubview(collectionView)
        // 蒙版挂在不滚动的容器上，左右渐隐固定在视口两边，
        // 不跟着 collection view 的内容偏移一起移动。
        layer.mask = maskLayer
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        collectionView.frame = bounds
        updateMask()
        if bounds.size != lastBoundsSize {
            lastBoundsSize = bounds.size
            layout.invalidateLayout()
            onBoundsSizeChange?()
        }
    }

    func setAxis(_ axis: ReaderFilmAxis) {
        currentAxis = axis
        collectionView.alwaysBounceHorizontal = axis == .bottom
        collectionView.alwaysBounceVertical = axis == .side
        updateMask()
    }

    private func updateMask() {
        maskLayer.frame = bounds
        let horizontal = currentAxis == .bottom
        let span = max(1, horizontal ? bounds.width : bounds.height)
        let referenceFade: CGFloat = horizontal ? 98.4 : 76.8
        let fade = min(referenceFade, span * 0.45)
        let ratio = max(0, min(0.45, fade / span))
        maskLayer.startPoint = horizontal ? CGPoint(x: 0, y: 0.5) : CGPoint(x: 0.5, y: 0)
        maskLayer.endPoint = horizontal ? CGPoint(x: 1, y: 0.5) : CGPoint(x: 0.5, y: 1)
        maskLayer.locations = [
            NSNumber(value: 0),
            NSNumber(value: Double(ratio)),
            NSNumber(value: Double(1 - ratio)),
            NSNumber(value: 1),
        ]
    }
}

private final class MangaFilmstripLayout: UICollectionViewLayout {
    var axis: ReaderFilmAxis = .bottom
    var dense = false

    private var cellSize: CGSize {
        FilmstripMetrics.cellSize(for: axis)
    }

    var step: CGFloat {
        FilmstripMetrics.step(for: axis, dense: dense)
    }

    private func leadingPad(in bounds: CGRect) -> CGFloat {
        let horizontal = axis == .bottom
        let span = horizontal ? bounds.width : bounds.height
        let extent = horizontal ? cellSize.width : cellSize.height
        return span / 2 - extent / 2
    }

    override var collectionViewContentSize: CGSize {
        guard let collectionView else { return .zero }
        let count = collectionView.numberOfItems(inSection: 0)
        let bounds = collectionView.bounds
        guard count > 0 else { return bounds.size }
        let extra = CGFloat(count - 1) * step
        if axis == .bottom {
            return CGSize(width: bounds.width + extra, height: bounds.height)
        }
        return CGSize(width: bounds.width, height: bounds.height + extra)
    }

    private func itemFrame(index: Int, bounds: CGRect) -> CGRect {
        let horizontal = axis == .bottom
        let leading = leadingPad(in: bounds)
        if horizontal {
            return CGRect(
                x: leading + CGFloat(index) * step,
                y: (bounds.height - cellSize.height) / 2,
                width: cellSize.width,
                height: cellSize.height
            )
        }
        return CGRect(
            x: (bounds.width - cellSize.width) / 2,
            y: leading + CGFloat(index) * step,
            width: cellSize.width,
            height: cellSize.height
        )
    }

    override func layoutAttributesForElements(in rect: CGRect) -> [UICollectionViewLayoutAttributes]? {
        guard let collectionView else { return nil }
        let count = collectionView.numberOfItems(inSection: 0)
        guard count > 0, step > 0 else { return [] }
        let bounds = collectionView.bounds
        let horizontal = axis == .bottom
        let leading = leadingPad(in: bounds)
        let extent = horizontal ? cellSize.width : cellSize.height
        let minCoord = horizontal ? rect.minX : rect.minY
        let maxCoord = horizontal ? rect.maxX : rect.maxY
        let lower = max(0, Int(ceil((minCoord - leading - extent) / step)))
        let upper = min(count - 1, Int(floor((maxCoord - leading) / step)))
        guard lower <= upper else { return [] }
        return (lower...upper).map { index in
            let attributes = UICollectionViewLayoutAttributes(
                forCellWith: IndexPath(item: index, section: 0)
            )
            attributes.frame = itemFrame(index: index, bounds: bounds)
            attributes.zIndex = index
            return attributes
        }
    }

    override func layoutAttributesForItem(at indexPath: IndexPath) -> UICollectionViewLayoutAttributes? {
        guard let collectionView else { return nil }
        let count = collectionView.numberOfItems(inSection: 0)
        guard indexPath.item >= 0, indexPath.item < count else { return nil }
        let attributes = UICollectionViewLayoutAttributes(forCellWith: indexPath)
        attributes.frame = itemFrame(index: indexPath.item, bounds: collectionView.bounds)
        attributes.zIndex = indexPath.item
        return attributes
    }

    override func shouldInvalidateLayout(forBoundsChange newBounds: CGRect) -> Bool {
        guard let collectionView else { return false }
        return newBounds.size != collectionView.bounds.size
    }
}

@MainActor
private final class MangaFilmstripCell: UICollectionViewCell {
    static let reuseIdentifier = "MangaFilmstripCell"

    private let thumbView = UIView()
    private let imageView = UIImageView()
    private let softBlurImageView = UIImageView()
    private let strongBlurImageView = UIImageView()
    private let spinner = UIActivityIndicatorView(style: .medium)

    private var loadTask: Task<Void, Never>?
    private var blurTask: Task<Void, Never>?
    private var unit: ReaderUnit?
    private var unitID: String?
    private var pageIndex = -1
    private var enabled = false
    private var active = false
    private var dense = false
    private var axis: ReaderFilmAxis = .bottom
    private var edgeBlurStrength: CGFloat = 0

    override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = .clear
        contentView.backgroundColor = .clear
        contentView.clipsToBounds = false
        contentView.layer.masksToBounds = false
        contentView.layer.shadowColor = UIColor.black.cgColor
        contentView.layer.shadowOpacity = 0
        contentView.layer.shadowRadius = 0
        contentView.layer.shadowOffset = .zero
        layer.zPosition = 0

        thumbView.backgroundColor = UIColor.white.withAlphaComponent(0.08)
        thumbView.layer.cornerRadius = FilmstripMetrics.cornerRadius
        thumbView.layer.masksToBounds = true
        thumbView.layer.borderColor = UIColor.white.withAlphaComponent(0.10).cgColor
        thumbView.layer.borderWidth = 1
        contentView.addSubview(thumbView)

        imageView.contentMode = .scaleAspectFill
        imageView.clipsToBounds = true
        thumbView.addSubview(imageView)

        for blurView in [softBlurImageView, strongBlurImageView] {
            blurView.contentMode = .scaleToFill
            blurView.clipsToBounds = true
            blurView.isUserInteractionEnabled = false
            blurView.alpha = 0
            thumbView.addSubview(blurView)
        }

        spinner.hidesWhenStopped = true
        spinner.color = UIColor.white.withAlphaComponent(0.55)
        spinner.transform = CGAffineTransform(scaleX: 0.7, y: 0.7)
        thumbView.addSubview(spinner)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        thumbView.frame = contentView.bounds
        imageView.frame = thumbView.bounds
        softBlurImageView.frame = thumbView.bounds
        strongBlurImageView.frame = thumbView.bounds
        spinner.center = CGPoint(x: thumbView.bounds.midX, y: thumbView.bounds.midY)
        contentView.layer.shadowPath = UIBezierPath(
            roundedRect: contentView.bounds,
            cornerRadius: FilmstripMetrics.cornerRadius
        ).cgPath
    }

    override func prepareForReuse() {
        super.prepareForReuse()
        loadTask?.cancel()
        loadTask = nil
        blurTask?.cancel()
        blurTask = nil
        imageView.image = nil
        softBlurImageView.image = nil
        strongBlurImageView.image = nil
        softBlurImageView.alpha = 0
        strongBlurImageView.alpha = 0
        edgeBlurStrength = 0
        spinner.stopAnimating()
        enabled = false
        unit = nil
        active = false
        dense = false
        axis = .bottom
        unitID = nil
        pageIndex = -1
        layer.zPosition = 0
        contentView.transform = .identity
        contentView.layer.shadowOpacity = 0
        contentView.layer.shadowRadius = 0
        contentView.layer.shadowOffset = .zero
        thumbView.layer.borderColor = UIColor.white.withAlphaComponent(0.10).cgColor
        thumbView.layer.borderWidth = 1
    }

    func configure(
        unit: ReaderUnit,
        page: Int,
        enabled: Bool,
        active: Bool,
        dense: Bool,
        axis: ReaderFilmAxis
    ) {
        loadTask?.cancel()
        loadTask = nil
        blurTask?.cancel()
        blurTask = nil
        self.unit = unit
        self.unitID = unit.id
        self.pageIndex = page
        self.enabled = enabled
        self.active = active
        self.dense = dense
        self.axis = axis

        imageView.image = nil
        softBlurImageView.image = nil
        strongBlurImageView.image = nil
        softBlurImageView.alpha = 0
        strongBlurImageView.alpha = 0
        edgeBlurStrength = 0
        spinner.stopAnimating()
        layer.zPosition = active ? 1000 : CGFloat(max(page, 0))
        applyAppearance(active: active, dense: dense, axis: axis)

        let key = MangaPageImageStore.shared.key(unit: unit, page: page)
        if let cached = MangaPageImageStore.shared.cachedImage(forKey: key) {
            setImage(cached)
            return
        }
        guard enabled else { return }
        spinner.startAnimating()
        startLoading(unit: unit, page: page)
    }

    func setActive(_ active: Bool, dense: Bool, axis: ReaderFilmAxis, animated: Bool) {
        if self.active == active, self.dense == dense, self.axis == axis {
            layer.zPosition = active ? 1000 : CGFloat(max(pageIndex, 0))
            return
        }
        self.active = active
        self.dense = dense
        self.axis = axis
        layer.zPosition = active ? 1000 : CGFloat(max(pageIndex, 0))
        if animated {
            UIView.animate(
                withDuration: 0.16,
                delay: 0,
                options: [.curveEaseOut, .allowUserInteraction, .beginFromCurrentState],
                animations: {
                    self.applyAppearance(active: active, dense: dense, axis: axis)
                }
            )
        } else {
            applyAppearance(active: active, dense: dense, axis: axis)
        }
    }

    func cancelLoading() {
        loadTask?.cancel()
        loadTask = nil
        spinner.stopAnimating()
    }

    func setLoadingEnabled(_ allowed: Bool) {
        guard enabled != allowed else { return }
        enabled = allowed
        if allowed {
            guard imageView.image == nil, let unit, pageIndex >= 0 else { return }
            loadTask?.cancel()
            loadTask = nil
            spinner.startAnimating()
            startLoading(unit: unit, page: pageIndex)
        } else if imageView.image == nil {
            loadTask?.cancel()
            loadTask = nil
            spinner.stopAnimating()
        }
    }

    func setEdgeBlur(_ strength: CGFloat) {
        let clamped = max(0, min(1, strength))
        guard edgeBlurStrength != clamped else { return }
        edgeBlurStrength = clamped
        applyBlurAlpha()
    }

    private func applyBlurPack(_ pack: MangaThumbnailBlurPack) {
        softBlurImageView.image = pack.soft
        strongBlurImageView.image = pack.strong
        applyBlurAlpha()
    }

    private func applyBlurAlpha() {
        guard edgeBlurStrength > 0.02,
            softBlurImageView.image != nil,
            strongBlurImageView.image != nil
        else {
            softBlurImageView.alpha = 0
            strongBlurImageView.alpha = 0
            return
        }
        if edgeBlurStrength < 0.5 {
            softBlurImageView.alpha = edgeBlurStrength * 2
            strongBlurImageView.alpha = 0
        } else {
            softBlurImageView.alpha = 1
            strongBlurImageView.alpha = (edgeBlurStrength - 0.5) * 2
        }
    }

    private func startBlurPackLoad(
        unit: ReaderUnit,
        page: Int,
        image: UIImage,
        axis: ReaderFilmAxis
    ) {
        let scale = UIScreen.main.scale
        if let cached = MangaThumbnailBlurStore.shared.cachedPack(
            unit: unit,
            page: page,
            axis: axis,
            scale: scale
        ) {
            applyBlurPack(cached)
            return
        }
        blurTask?.cancel()
        blurTask = Task { @MainActor [weak self] in
            let pack = await MangaThumbnailBlurStore.shared.loadPack(
                unit: unit,
                page: page,
                axis: axis,
                image: image,
                scale: scale
            )
            guard !Task.isCancelled, let self,
                self.unitID == unit.id,
                self.pageIndex == page,
                self.axis == axis,
                let pack
            else { return }
            self.applyBlurPack(pack)
        }
    }

    private func applyAppearance(active: Bool, dense: Bool, axis: ReaderFilmAxis) {
        let scale: CGFloat = active ? (axis == .bottom ? 1.1 : 1.08) : 1
        let nudgeX: CGFloat = active && axis == .side ? -2 : 0
        let nudgeY: CGFloat = active && axis == .bottom ? -2 : 0
        contentView.transform = active
            ? CGAffineTransform(scaleX: scale, y: scale).translatedBy(x: nudgeX, y: nudgeY)
            : .identity

        thumbView.layer.borderColor = active
            ? FilmstripMetrics.activeBorderColor.cgColor
            : UIColor.white.withAlphaComponent(0.10).cgColor
        thumbView.layer.borderWidth = active ? 2 : 1

        contentView.layer.shadowColor = UIColor.black.cgColor
        contentView.layer.shadowOpacity = active ? 0.55 : (dense ? 0.6 : 0)
        contentView.layer.shadowRadius = active ? 8 : (dense ? 5 : 0)
        if active {
            contentView.layer.shadowOffset = CGSize(width: 0, height: 6)
        } else if dense {
            contentView.layer.shadowOffset = CGSize(
                width: axis == .bottom ? -5 : 0,
                height: axis == .side ? -5 : 0
            )
        } else {
            contentView.layer.shadowOffset = .zero
        }
    }

    private func startLoading(unit: ReaderUnit, page: Int) {
        let unitID = unit.id
        loadTask = Task { @MainActor [weak self] in
            let requestID = UUID()
            let acquired = await MangaThumbnailLoadLimiter.shared.acquire(requestID)
            guard acquired else { return }
            guard !Task.isCancelled else {
                await MangaThumbnailLoadLimiter.shared.release()
                return
            }
            let result = await MangaPageImageStore.shared.load(
                unit: unit,
                page: page,
                foreground: false
            )
            await MangaThumbnailLoadLimiter.shared.release()
            guard !Task.isCancelled, let self,
                self.unitID == unitID, self.pageIndex == page
            else { return }
            if let image = result.image {
                self.setImage(image)
            } else {
                self.spinner.stopAnimating()
            }
        }
    }

    private func setImage(_ image: UIImage) {
        imageView.image = image
        spinner.stopAnimating()
        if let unit, pageIndex >= 0 {
            startBlurPackLoad(unit: unit, page: pageIndex, image: image, axis: axis)
        }
    }
}

/// 胶片带的缩略图最多同时拉 2 张，和 Android 的做法一致，
/// 避免快速拖动时几十个请求同时抢占主画面/预取的连接。
private actor MangaThumbnailLoadLimiter {
    static let shared = MangaThumbnailLoadLimiter()

    private let limit = 2
    private var active = 0
    private var waiters: [UUID: CheckedContinuation<Bool, Never>] = [:]
    private var order: [UUID] = []

    func acquire(_ id: UUID) async -> Bool {
        if Task.isCancelled {
            return false
        }
        if active < limit {
            active += 1
            return true
        }
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                if Task.isCancelled {
                    continuation.resume(returning: false)
                } else {
                    waiters[id] = continuation
                    order.append(id)
                }
            }
        } onCancel: {
            Task { await self.cancel(id) }
        }
    }

    func cancel(_ id: UUID) {
        if let continuation = waiters.removeValue(forKey: id) {
            continuation.resume(returning: false)
        }
    }

    func release() {
        while !order.isEmpty {
            let id = order.removeFirst()
            if let continuation = waiters.removeValue(forKey: id) {
                continuation.resume(returning: true)
                return
            }
        }
        active = max(0, active - 1)
    }
}
