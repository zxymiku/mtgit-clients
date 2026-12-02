using System;
using System.IO;
using System.Runtime.InteropServices;
using SolidWorks.Interop.sldworks;

namespace Mtgit
{
    public sealed class SolidWorksSession : IDisposable
    {
        private const string ProgId = "SldWorks.Application";
        private const int AssemblyDocument = 2;
        private const int Silent = 1;
        private const int ReadOnly = 2;
        private const int DontRebuild = 1;
        private const int TypeElementNotFound = unchecked((int)0x8002802B);
        private const int NoInterface = unchecked((int)0x80004002);
        private readonly ISldWorks app;
        private readonly bool ownsInstance;
        private readonly string originalDirectory;
        private readonly string originalDocument;

        public string Revision { get; private set; }
        public bool UsedActiveInstance { get { return !ownsInstance; } }

        public SolidWorksSession(bool alreadyRunning)
        {
            object instance;
            try
            {
                instance = Marshal.GetActiveObject(ProgId);
            }
            catch (COMException)
            {
                instance = Activator.CreateInstance(Type.GetTypeFromProgID(ProgId, true));
                ownsInstance = !alreadyRunning;
            }

            try
            {
                // Calling through the installed interop interfaces avoids PowerShell's
                // dynamic COM lookup against the registered type library.
                app = (ISldWorks)instance;
                Revision = app.RevisionNumber();
                originalDirectory = app.GetCurrentWorkingDirectory();
                var active = app.ActiveDoc as IModelDoc2;
                originalDocument = active == null ? null : active.GetTitle();
                if (ownsInstance) app.Visible = true;
            }
            catch
            {
                Dispose();
                throw;
            }
        }

        public ExportResult Export(string src, string dst, int documentType, string rel,
                                   string snapshotRoot, bool selectedFilesOnly, string temporaryStep)
        {
            var result = new ExportResult { rel = rel, stage = "open_doc" };
            IModelDoc2 document = null;
            bool openedHere = false;
            try
            {
                // OpenDoc7 leaves the working directory unchanged. Set it for linked parts
                // and assemblies so references can resolve against the checked-out revision.
                app.SetCurrentWorkingDirectory(Path.GetDirectoryName(src));
                if (selectedFilesOnly)
                {
                    var dependencies = app.GetDocumentDependencies2(src, true, false, false) as Array;
                    if (dependencies != null && dependencies.Length > 0)
                    {
                        result.stage = "needs_dependencies";
                        result.error = "零件引用了该提交中的其他文件。";
                        return result;
                    }
                }
                document = app.GetOpenDocumentByName(src) as IModelDoc2;
                if (document == null)
                {
                    document = Open(src, documentType, result);
                    openedHere = document != null;
                }
                if (document == null)
                    throw new InvalidOperationException(String.Format(
                        "SolidWorks 无法打开此文件 (openErr={0}, openWarn={1})。请检查模型及本机 SolidWorks 版本。",
                        result.openErr, result.openWarn));
                if (!SamePath(document.GetPathName(), src))
                {
                    openedHere = false;
                    throw new InvalidOperationException("SolidWorks 返回了同名的其他文件。请关闭该文件后重试。");
                }

                result.stage = "activate_doc";
                var active = app.ActiveDoc as IModelDoc2;
                if (active == null || !SamePath(active.GetPathName(), src))
                {
                    active = app.ActivateDoc3(document.GetTitle(), false, DontRebuild,
                                              ref result.activateErr) as IModelDoc2;
                }
                if (active == null || !SamePath(active.GetPathName(), src))
                    throw new InvalidOperationException("SolidWorks 无法激活任务指定的模型。");

                if (documentType == AssemblyDocument)
                {
                    result.stage = "resolve_asm";
                    CheckAssembly((IAssemblyDoc)active, snapshotRoot);
                }
                else if (!selectedFilesOnly && !String.IsNullOrEmpty(snapshotRoot))
                {
                    result.stage = "resolve_part";
                    CheckPart(active, snapshotRoot);
                }

                result.stage = "save_step";
                // SolidWorks requires an active document for neutral-format export.
                bool saved = active.Extension.SaveAs(temporaryStep, 0, Silent, null,
                                                     ref result.saveErr, ref result.saveWarn);
                if (!saved || !ValidStep(temporaryStep))
                    throw new InvalidOperationException(String.Format(
                        "SolidWorks 未输出有效 STEP 文件 (saveErr={0}, saveWarn={1})。",
                        result.saveErr, result.saveWarn));

                Directory.CreateDirectory(Path.GetDirectoryName(dst));
                // Replace only after a complete export. A failed export leaves prior files intact.
                string incoming = dst + ".mtgit-" + Guid.NewGuid().ToString("N") + ".tmp";
                try
                {
                    File.Copy(temporaryStep, incoming);
                    if (File.Exists(dst)) File.Replace(incoming, dst, null);
                    else File.Move(incoming, dst);
                }
                finally
                {
                    if (File.Exists(incoming)) File.Delete(incoming);
                }
                result.stepBytes = new FileInfo(dst).Length;
                result.ok = true;
                result.stage = "done";
            }
            catch (Exception error)
            {
                result.error = error.Message;
                var com = error as COMException;
                if (com != null)
                {
                    result.error = String.Format("HRESULT 0x{0:X8}：{1}", com.ErrorCode, error.Message);
                    result.bindingFailure = com.ErrorCode == TypeElementNotFound || com.ErrorCode == NoInterface;
                }
            }
            finally
            {
                if (openedHere) TryCleanup(() => app.CloseDoc(document.GetTitle()));
                TryCleanup(() => File.Delete(temporaryStep));
            }
            return result;
        }

        private IModelDoc2 Open(string path, int documentType, ExportResult result)
        {
            var specification = app.GetOpenDocSpec(path) as IDocumentSpecification;
            if (specification != null)
            {
                specification.DocumentType = documentType;
                specification.Silent = true;
                specification.ReadOnly = true;
                try
                {
                    var document = app.OpenDoc7(specification);
                    result.openErr = specification.Error;
                    result.openWarn = specification.Warning;
                    if (document != null) return document;
                }
                catch (COMException error)
                {
                    if (error.ErrorCode != TypeElementNotFound) throw;
                }
            }
            return app.OpenDoc6(path, documentType, Silent | ReadOnly, "",
                                ref result.openErr, ref result.openWarn);
        }

        private static void CheckAssembly(IAssemblyDoc assembly, string snapshotRoot)
        {
            assembly.ResolveAllLightWeightComponents(false);
            if (String.IsNullOrEmpty(snapshotRoot)) return;
            string prefix = snapshotRoot.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
            foreach (object item in (assembly.GetComponents(false) as Array ?? new object[0]))
            {
                var component = item as IComponent2;
                if (component == null || component.IsSuppressed() || component.IsVirtual) continue;
                if (!component.GetPathName().StartsWith(prefix, StringComparison.OrdinalIgnoreCase) ||
                    component.GetModelDoc2() == null)
                    throw new InvalidOperationException("装配依赖未从指定版本加载。请确认依赖已提交，并关闭加载了同名零件的文档后重试。");
            }
        }

        private static void CheckPart(IModelDoc2 part, string snapshotRoot)
        {
            var dependencies = part.GetDependencies2(true, true, false) as Array;
            if (dependencies == null) return;
            string prefix = snapshotRoot.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
            // GetDependencies2 returns alternating names and absolute paths.
            for (int i = 1; i < dependencies.Length; i += 2)
            {
                string file = dependencies.GetValue(i) as string;
                if (String.IsNullOrEmpty(file) || !Path.IsPathRooted(file) ||
                    !Path.GetFullPath(file).StartsWith(prefix, StringComparison.OrdinalIgnoreCase) ||
                    !File.Exists(file))
                    throw new InvalidOperationException("零件依赖未从指定提交加载。请确认引用文件已提交，并关闭同名文档后重试。");
            }
        }

        private static bool SamePath(string a, string b)
        {
            return String.Equals(a, b, StringComparison.OrdinalIgnoreCase);
        }

        private static bool ValidStep(string path)
        {
            if (!File.Exists(path) || new FileInfo(path).Length <= 32) return false;
            using (var stream = new StreamReader(path))
            {
                const string signature = "ISO-10303-21;";
                var header = new char[signature.Length];
                return stream.ReadBlock(header, 0, header.Length) == header.Length &&
                       new string(header) == signature;
            }
        }

        private static void TryCleanup(Action action)
        {
            try { action(); }
            catch (COMException) { }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }

        public void Dispose()
        {
            if (app == null) return;
            if (ownsInstance)
            {
                TryCleanup(() => app.ExitApp());
                return;
            }
            if (!String.IsNullOrEmpty(originalDirectory))
                TryCleanup(() => app.SetCurrentWorkingDirectory(originalDirectory));
            if (!String.IsNullOrEmpty(originalDocument))
                TryCleanup(() => { int error = 0; app.ActivateDoc3(originalDocument, false, DontRebuild, ref error); });
        }
    }

    public sealed class ExportResult
    {
        public string rel = "";
        public bool ok;
        public long stepBytes;
        public int openErr;
        public int openWarn;
        public int activateErr;
        public int saveErr;
        public int saveWarn;
        public string stage = "";
        public string error = "";
        public bool bindingFailure;
    }
}
