import com.github.weisj.jsvg.SVGDocument;
import com.github.weisj.jsvg.attributes.ViewBox;
import com.github.weisj.jsvg.parser.LoaderContext;
import com.github.weisj.jsvg.parser.SVGLoader;

import java.awt.Graphics2D;
import java.awt.RenderingHints;
import java.awt.image.BufferedImage;
import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import javax.imageio.ImageIO;

/** 将「嫩芽抽枝」预渲染成 SystemUI 可以直接播放的帧动画，渲染器不打入 APK。 */
public final class NotificationIcons {
    private static final int SIZE = 96; // 24dp @ xxxhdpi
    private static final int FRAMES = 130;
    private static final int FRAME_MS = 70;
    private static final int AMBIENT_STEP = 13;
    private static final String SMALL = "ic_stat_rclaw";
    private static final String LARGE = "ic_large_rclaw";

    // 与 rclaw-tree.svg 的五条路径逐点对应。树根 y = 1103，枝叶先拔高再舒展。
    private static final Map<String, String> SEED = Map.of(
            "trunk", "M551 1103C576 1072 587 1035 592 988C596 946 586 916 567 890C546 862 515 847 488 837L461 795C521 798 577 835 607 866L630 892L672 839C697 800 750 765 820 747C769 749 722 758 670 801C682 709 777 658 918 665C904 730 898 774 860 808C821 844 769 850 741 848C731 848 715 846 707 842C666 857 637 909 635 964C633 1019 642 1074 680 1103Z",
            "bough", "M582 788L594 811L596 816C603 824 609 848 608 855C607 858 606 862 605 873L622 904L640 875C630 847 629 829 640 814C644 806 644 794 640 785L630 767L605 768Z",
            "crown", "M580 814C569 795 566 772 580 749C584 740 592 729 599 722C604 717 610 712 615 707C635 725 665 766 640 785C637 766 614 758 609 783C605 792 605 803 599 807L580 814Z",
            "leaves", "M314 678C415 656 535 715 562 809C570 836 543 823 524 807C505 790 454 761 407 748C474 779 549 848 501 849C461 853 442 842 420 831C365 801 345 740 314 678Z",
            "shoot", "M551 1103C583 1052 587 1005 603 949C625 857 700 790 779 784C672 814 637 892 612 967C603 1008 582 1077 551 1103Z");
    private static final Pattern BRANCH = Pattern.compile("fill=\"url\\(#(\\w+)\\)\" d=\"([^\"]+)\"");
    private static final Pattern POINT = Pattern.compile("(\\d+) (\\d+)");

    private static double ease(double t) {
        t = Math.max(0, Math.min(1, t));
        return t * t * t * (10 + t * (-15 + 6 * t));
    }

    private static double growth(double phase) {
        phase -= Math.floor(phase);
        return ease(phase / .565) * (1 - ease((phase - .61) / .39));
    }

    private static double lerp(String start, String end, double progress) {
        int from = Integer.parseInt(start);
        return Math.round((from + (Integer.parseInt(end) - from) * progress) * 100) / 100.0;
    }

    private static String interpolate(String svg, double width, double height) {
        Matcher paths = BRANCH.matcher(svg);
        if (paths.results().count() != SEED.size()) throw new IllegalArgumentException("Unexpected tree paths");
        String result = paths.replaceAll(path -> {
            String seed = SEED.get(path.group(1));
            String mature = path.group(2);
            if (seed == null || !POINT.matcher(seed).replaceAll("@").equals(POINT.matcher(mature).replaceAll("@"))) {
                throw new IllegalArgumentException("Update sapling path for " + path.group(1));
            }
            Matcher start = POINT.matcher(seed);
            String d = POINT.matcher(mature).replaceAll(point -> {
                if (!start.find()) throw new IllegalArgumentException("Missing sapling coordinate");
                return lerp(start.group(1), point.group(1), width) + " " + lerp(start.group(2), point.group(2), height);
            });
            return path.group().replace(mature, d);
        });
        return result;
    }

    private static BufferedImage render(String svg) {
        SVGDocument doc = new SVGLoader().load(new ByteArrayInputStream(svg.getBytes(StandardCharsets.UTF_8)),
                null, LoaderContext.builder().build());
        BufferedImage image = new BufferedImage(SIZE, SIZE, BufferedImage.TYPE_INT_ARGB);
        Graphics2D canvas = image.createGraphics();
        try {
            canvas.setRenderingHint(RenderingHints.KEY_ANTIALIASING, RenderingHints.VALUE_ANTIALIAS_ON);
            doc.render((java.awt.Component) null, canvas, new ViewBox(0, 0, SIZE, SIZE));
        } finally {
            canvas.dispose();
        }
        return image;
    }

    // 状态栏常将所有 RGB 统一着色。仅在绿色树形内降低 alpha，保留纯白实底和圆角，
    // 避免单色模式下只剩白块。通知大图直接使用原色帧。
    private static BufferedImage statusIcon(BufferedImage image) {
        for (int y = 0; y < SIZE; y++) {
            for (int x = 0; x < SIZE; x++) {
                int argb = image.getRGB(x, y);
                int green = (argb >> 8) & 255;
                int chroma = green - Math.min((argb >> 16) & 255, argb & 255);
                int cutout = Math.min(136, Math.max(0, chroma * 3 / 2));
                image.setRGB(x, y, argb - (cutout << 24));
            }
        }
        return image;
    }

    public static void generate(File logo, File res) throws IOException {
        String svg = Files.readString(logo.toPath());
        Path png = Files.createDirectories(res.toPath().resolve("drawable-xxxhdpi"));
        Path xml = Files.createDirectories(res.toPath().resolve("drawable"));
        Path values = Files.createDirectories(res.toPath().resolve("values"));
        ImageIO.write(statusIcon(render(svg)), "png", png.resolve(SMALL + "_tree.png").toFile());

        StringBuilder frames = new StringBuilder("<animation-list xmlns:android=\"http://schemas.android.com/apk/res/android\" android:oneshot=\"false\">\n");
        StringBuilder ambient = new StringBuilder("<array name=\"ICON_ambient\">\n");
        double lastWidth = -1, lastHeight = -1;
        int frame = 0;
        for (int i = 0; i < FRAMES; i++) {
            double phase = (double) i / FRAMES;
            double width = growth(phase - .0185);
            double height = growth(phase + .0185);
            // 两端缓入缓出时复用几乎相同的位图，时长和抽帧位置不变。
            if (Math.max(Math.abs(lastWidth - width), Math.abs(lastHeight - height)) > .012) {
                frame = i;
                lastWidth = width;
                lastHeight = height;
                BufferedImage image = render(interpolate(svg, width, height));
                ImageIO.write(image, "png", png.resolve(LARGE + "_" + i + ".png").toFile());
                ImageIO.write(statusIcon(image), "png", png.resolve(SMALL + "_" + i + ".png").toFile());
            }
            frames.append("<item android:duration=\"").append(FRAME_MS)
                    .append("\" android:drawable=\"@drawable/ICON_").append(frame).append("\"/>\n");
            if (i % AMBIENT_STEP == 0) ambient.append("<item>@drawable/ICON_").append(frame).append("</item>\n");
        }
        frames.append("</animation-list>");
        ambient.append("</array>\n");
        StringBuilder resources = new StringBuilder("<resources>\n<integer name=\"rclaw_ambient_ms\">")
                .append(FRAME_MS * AMBIENT_STEP).append("</integer>\n");
        for (String name : new String[]{SMALL, LARGE}) {
            Files.writeString(xml.resolve(name + "_busy.xml"), frames.toString().replace("ICON", name));
            resources.append(ambient.toString().replace("ICON", name));
        }
        Files.writeString(values.resolve("rclaw_ambient.xml"), resources.append("</resources>"));
    }
}
