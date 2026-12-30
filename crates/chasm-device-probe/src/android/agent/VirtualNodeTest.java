import java.lang.reflect.Field;

public final class VirtualNodeTest {
    // Compose 1.9.1 has no LayoutInfo getter for this private LayoutNode field.
    private static final class LayoutNode {
        private final boolean isVirtual;

        LayoutNode(boolean virtual) {
            isVirtual = virtual;
        }
    }

    public static void main(String[] args) throws Exception {
        Field flag = ProbeAgent.virtualFlag(new ClassLoader() {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals("androidx.compose.ui.node.LayoutNode")) {
                    return LayoutNode.class;
                }
                throw new ClassNotFoundException(name);
            }
        });
        if (flag == null || !flag.getBoolean(new LayoutNode(true))
                || flag.getBoolean(new LayoutNode(false))) {
            throw new AssertionError("virtual layouts must be distinguished from placed nodes");
        }
    }
}
